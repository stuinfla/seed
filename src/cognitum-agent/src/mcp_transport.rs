//! MCP Streamable HTTP transport for ADR-047.
//!
//! JSON-RPC over HTTP at `/mcp` on port 8444.  Handles POST (requests),
//! GET (SSE placeholder), and OPTIONS (CORS).  DNS rebinding protection
//! via Origin validation.  No new dependencies.

use crate::http::{self, Request, Response};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

// ── JSON-RPC types ──────────────────────────────────────────────────

/// JSON-RPC 2.0 request.
#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
    /// Absent for notifications.
    pub id: Option<serde_json::Value>,
}

/// JSON-RPC 2.0 response.
#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
    /// Echoed from request. Null for notifications (should not be sent).
    pub id: serde_json::Value,
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl JsonRpcResponse {
    fn success(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self { jsonrpc: "2.0", result: Some(result), error: None, id }
    }

    fn error(id: serde_json::Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            result: None,
            error: Some(JsonRpcError { code, message: message.into(), data: None }),
            id,
        }
    }
}

// ── MCP handler callback ────────────────────────────────────────────

/// Trait for handling MCP JSON-RPC requests.
///
/// Implemented by the MCP server (`mcp.rs`). Separated here as a trait
/// so the transport can be tested independently and the MCP logic can
/// evolve without touching transport code.
pub trait McpHandler: Send + Sync {
    /// Handle a single JSON-RPC request. Return `None` for notifications.
    fn handle_request(&self, req: &JsonRpcRequest) -> Option<JsonRpcResponse>;

    /// Opaque session identifier for the `X-MCP-Session` header.
    fn session_id(&self) -> &str;
}

// ── Path matching ───────────────────────────────────────────────────

/// MCP Streamable HTTP endpoint path.
pub const MCP_HTTP_PATH: &str = "/mcp";

/// Check if a request targets the MCP endpoint.
pub fn is_mcp_request(req: &Request) -> bool {
    let path = req.path.split('?').next().unwrap_or(&req.path);
    let path = path.trim_end_matches('/');
    path == MCP_HTTP_PATH
}

// ── Origin validation ───────────────────────────────────────────────

/// Validate Origin header for DNS rebinding protection.
/// Allows localhost, Seed USB address, cognitum.local, and file:// origins.
fn is_allowed_origin(origin: &str) -> bool {
    let o = origin.to_lowercase();
    o.contains("localhost") || o.contains("127.0.0.1") || o.contains("[::1]")
        || o.contains("169.254.42.1")
        || o.contains("cognitum.local")
        || o == "null" || o.starts_with("file://")
}

// ── Request handlers ────────────────────────────────────────────────

/// Handle an MCP Streamable HTTP request.
pub fn handle_mcp_http(req: &Request, handler: &dyn McpHandler) -> Response {
    match req.method.as_str() {
        "POST" => handle_mcp_post(req, handler),
        "GET" => handle_mcp_get(),
        "OPTIONS" => handle_mcp_options(),
        _ => Response::error(405, "Method not allowed"),
    }
}

/// POST handler: parse JSON-RPC from body, dispatch, return response.
fn handle_mcp_post(req: &Request, handler: &dyn McpHandler) -> Response {
    // DNS rebinding protection: reject disallowed cross-origin requests
    if let Some(origin) = req.headers.get("origin") {
        if !is_allowed_origin(origin) {
            return Response::error(403, "Origin not allowed");
        }
    }

    let body_str = match std::str::from_utf8(&req.body) {
        Ok(s) => s,
        Err(_) => return Response::error(400, "Invalid UTF-8 in request body"),
    };

    if body_str.trim().is_empty() {
        return Response::error(400, "Empty request body");
    }

    // Try single JSON-RPC request first
    if let Ok(rpc_req) = serde_json::from_str::<JsonRpcRequest>(body_str) {
        return dispatch_single(rpc_req, handler);
    }

    // Try batch (array of requests)
    if let Ok(batch) = serde_json::from_str::<Vec<JsonRpcRequest>>(body_str) {
        return dispatch_batch(batch, handler);
    }

    // Neither parsed — invalid JSON-RPC
    let err = JsonRpcResponse::error(
        serde_json::Value::Null,
        -32700, // Parse error
        "Invalid JSON-RPC request",
    );
    let body = serde_json::to_vec(&err).unwrap_or_default();
    Response {
        status: 400,
        status_text: "Bad Request",
        content_type: "application/json",
        body,
        extra_headers: Vec::new(),
    }
}

/// Dispatch a single JSON-RPC request and build an HTTP response.
fn dispatch_single(rpc_req: JsonRpcRequest, handler: &dyn McpHandler) -> Response {
    let is_notification = rpc_req.id.is_none();

    match handler.handle_request(&rpc_req) {
        Some(resp) => {
            let body = serde_json::to_vec(&resp).unwrap_or_default();
            Response {
                status: 200,
                status_text: "OK",
                content_type: "application/json",
                body,
                extra_headers: vec![
                    ("X-MCP-Session".into(), handler.session_id().into()),
                ],
            }
        }
        None if is_notification => {
            // Notification — no response body, 202 Accepted
            Response {
                status: 202,
                status_text: "Accepted",
                content_type: "application/json",
                body: Vec::new(),
                extra_headers: Vec::new(),
            }
        }
        None => {
            // Non-notification that returned None is unexpected — treat as internal error
            let err = JsonRpcResponse::error(
                serde_json::Value::Null,
                -32603,
                "Internal error: no response for request",
            );
            let body = serde_json::to_vec(&err).unwrap_or_default();
            Response {
                status: 500,
                status_text: "Internal Server Error",
                content_type: "application/json",
                body,
                extra_headers: Vec::new(),
            }
        }
    }
}

/// Dispatch a batch of JSON-RPC requests and build an HTTP response.
fn dispatch_batch(batch: Vec<JsonRpcRequest>, handler: &dyn McpHandler) -> Response {
    if batch.is_empty() {
        let err = JsonRpcResponse::error(
            serde_json::Value::Null,
            -32600,
            "Empty batch",
        );
        let body = serde_json::to_vec(&err).unwrap_or_default();
        return Response {
            status: 400,
            status_text: "Bad Request",
            content_type: "application/json",
            body,
            extra_headers: Vec::new(),
        };
    }

    let all_notifications = batch.iter().all(|r| r.id.is_none());
    let responses: Vec<JsonRpcResponse> = batch
        .iter()
        .filter_map(|r| handler.handle_request(r))
        .collect();

    if all_notifications && responses.is_empty() {
        return Response {
            status: 202,
            status_text: "Accepted",
            content_type: "application/json",
            body: Vec::new(),
            extra_headers: Vec::new(),
        };
    }

    let body = serde_json::to_vec(&responses).unwrap_or_default();
    Response {
        status: 200,
        status_text: "OK",
        content_type: "application/json",
        body,
        extra_headers: vec![
            ("X-MCP-Session".into(), handler.session_id().into()),
        ],
    }
}

/// GET handler: SSE event stream placeholder.
fn handle_mcp_get() -> Response {
    Response::json(501, &serde_json::json!({
        "error": "SSE event streams not yet implemented",
        "hint": "Use POST for JSON-RPC requests"
    }))
}

/// OPTIONS handler: CORS preflight for cross-origin MCP clients.
fn handle_mcp_options() -> Response {
    Response {
        status: 204,
        status_text: "No Content",
        content_type: "application/json",
        body: Vec::new(),
        extra_headers: vec![
            ("Access-Control-Allow-Origin".into(), "*".into()),
            ("Access-Control-Allow-Methods".into(), "GET, POST, OPTIONS".into()),
            ("Access-Control-Allow-Headers".into(), "Content-Type, X-MCP-Session".into()),
            ("Access-Control-Max-Age".into(), "86400".into()),
        ],
    }
}

// ── Listener ────────────────────────────────────────────────────────

/// Simple counting semaphore for MCP connection limiting.
/// Duplicated from main.rs because the main module is a binary crate
/// and its items are not importable by sibling modules.
struct Semaphore {
    count: std::sync::Mutex<usize>,
    max: usize,
}

impl Semaphore {
    fn new(max: usize) -> Self {
        Self { count: std::sync::Mutex::new(0), max }
    }

    fn try_acquire(&self) -> bool {
        let mut count = self.count.lock().unwrap();
        if *count < self.max {
            *count += 1;
            true
        } else {
            false
        }
    }

    fn release(&self) {
        let mut count = self.count.lock().unwrap();
        *count = count.saturating_sub(1);
    }
}

/// Default MCP HTTP port.
pub const MCP_DEFAULT_PORT: u16 = 8444;

/// Maximum concurrent MCP connections. Lower than the main API because
/// MCP requests are typically long-lived and fewer in number.
const MCP_MAX_CONNECTIONS: usize = 8;

/// Start the MCP Streamable HTTP listener on the given address.
///
/// Spawns a background thread that accepts connections and dispatches
/// MCP JSON-RPC requests. Returns immediately after binding.
///
/// `localhost_only` restricts the listener to 127.0.0.1 regardless of
/// the `bind` parameter — use this in virtual mode for safety.
pub fn start_mcp_http_listener(
    bind: &str,
    port: u16,
    handler: Arc<dyn McpHandler>,
    shutdown: Arc<AtomicBool>,
    localhost_only: bool,
) -> std::io::Result<()> {
    let bind_addr = if localhost_only {
        format!("127.0.0.1:{port}")
    } else {
        format!("{bind}:{port}")
    };

    let listener = std::net::TcpListener::bind(&bind_addr)?;
    eprintln!("  mcp: listening on {bind_addr} (Streamable HTTP)");

    let sem = Arc::new(Semaphore::new(MCP_MAX_CONNECTIONS));

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if shutdown.load(Ordering::Relaxed) {
                break;
            }

            let stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };

            // Short timeouts — MCP requests should be fast
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(30)));

            let permit = Arc::clone(&sem);
            if !permit.try_acquire() {
                let _ = Response::error(503, "MCP server busy")
                    .write_to_close(&mut &stream);
                continue;
            }

            let handler = Arc::clone(&handler);
            std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let peer = stream.peer_addr().ok().map(|a| a.to_string());
                    let mut reader: &std::net::TcpStream = &stream;
                    if let Some(mut req) = http::parse_request(&mut reader) {
                        req.peer_addr = peer;
                        let resp = if is_mcp_request(&req) {
                            handle_mcp_http(&req, handler.as_ref())
                        } else {
                            Response::error(404, "Only /mcp endpoint is available on this port")
                        };
                        let _ = resp.write_to_close(&mut &stream);
                    }
                }));
                permit.release();
            });
        }
    });

    Ok(())
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Stub MCP handler for testing.
    struct StubHandler {
        session: String,
    }

    impl StubHandler {
        fn new() -> Self {
            Self { session: "test-session-001".into() }
        }
    }

    impl McpHandler for StubHandler {
        fn handle_request(&self, req: &JsonRpcRequest) -> Option<JsonRpcResponse> {
            // Notifications (no id) return None
            let id = match &req.id {
                Some(id) => id.clone(),
                None => return None,
            };

            match req.method.as_str() {
                "initialize" => Some(JsonRpcResponse::success(id, serde_json::json!({
                    "protocolVersion": "2025-03-26",
                    "serverInfo": { "name": "cognitum-seed", "version": "0.1.0" }
                }))),
                "tools/list" => Some(JsonRpcResponse::success(id, serde_json::json!({
                    "tools": []
                }))),
                _ => Some(JsonRpcResponse::error(id, -32601, "Method not found")),
            }
        }

        fn session_id(&self) -> &str {
            &self.session
        }
    }

    fn make_request(method: &str, path: &str, body: &[u8]) -> Request {
        Request {
            method: method.to_string(),
            path: path.to_string(),
            headers: HashMap::new(),
            body: body.to_vec(),
            peer_addr: Some("127.0.0.1:12345".into()),
            client_cn: None,
        }
    }

    fn make_request_with_origin(method: &str, path: &str, body: &[u8], origin: &str) -> Request {
        let mut req = make_request(method, path, body);
        req.headers.insert("origin".into(), origin.into());
        req
    }

    // ── Path matching ───────────────────────────────────────────────

    #[test]
    fn test_is_mcp_request_exact() {
        let req = make_request("POST", "/mcp", b"");
        assert!(is_mcp_request(&req));
    }

    #[test]
    fn test_is_mcp_request_trailing_slash() {
        let req = make_request("POST", "/mcp/", b"");
        assert!(is_mcp_request(&req));
    }

    #[test]
    fn test_is_mcp_request_with_query() {
        let req = make_request("GET", "/mcp?session=abc", b"");
        assert!(is_mcp_request(&req));
    }

    #[test]
    fn test_is_mcp_request_invalid_paths() {
        for path in &["/api/v1/status", "/mcp2", "/mcps", "/MCP", "/", "/mcp/extra"] {
            let req = make_request("GET", path, b"");
            assert!(!is_mcp_request(&req), "should not match: {path}");
        }
    }

    // ── Origin validation ───────────────────────────────────────────

    #[test]
    fn test_origin_localhost_allowed() {
        assert!(is_allowed_origin("http://localhost:8444"));
        assert!(is_allowed_origin("http://127.0.0.1:8444"));
        assert!(is_allowed_origin("http://[::1]:8444"));
        assert!(is_allowed_origin("https://localhost"));
    }

    #[test]
    fn test_origin_seed_allowed() {
        assert!(is_allowed_origin("https://169.254.42.1:8443"));
        assert!(is_allowed_origin("http://169.254.42.1"));
        assert!(is_allowed_origin("https://cognitum.local:8443"));
        assert!(is_allowed_origin("http://cognitum.local"));
    }

    #[test]
    fn test_origin_file_allowed() {
        assert!(is_allowed_origin("null"));  // file:// sends "null"
        assert!(is_allowed_origin("file:///C:/Users/example/open.html"));
    }

    #[test]
    fn test_origin_blocked() {
        assert!(!is_allowed_origin("https://evil.com"));
        assert!(!is_allowed_origin("http://attacker.local"));
        assert!(!is_allowed_origin("https://192.168.1.100:8444"));
        assert!(!is_allowed_origin("http://10.0.0.1"));
    }

    // ── CORS preflight ──────────────────────────────────────────────

    #[test]
    fn test_options_cors_headers() {
        let req = make_request("OPTIONS", "/mcp", b"");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);

        assert_eq!(resp.status, 204);
        assert!(resp.body.is_empty());

        let headers: HashMap<_, _> = resp.extra_headers.into_iter().collect();
        assert_eq!(headers.get("Access-Control-Allow-Methods").map(|s| s.as_str()),
                   Some("GET, POST, OPTIONS"));
        assert!(headers.contains_key("Access-Control-Allow-Headers"));
        assert!(headers.contains_key("Access-Control-Max-Age"));
    }

    // ── GET (SSE placeholder) ───────────────────────────────────────

    #[test]
    fn test_get_returns_501() {
        let req = make_request("GET", "/mcp", b"");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 501);
    }

    // ── Method not allowed ──────────────────────────────────────────

    #[test]
    fn test_put_returns_405() {
        let req = make_request("PUT", "/mcp", b"");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 405);
    }

    #[test]
    fn test_delete_returns_405() {
        let req = make_request("DELETE", "/mcp", b"");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 405);
    }

    // ── POST: parse errors ──────────────────────────────────────────

    #[test]
    fn test_post_empty_body() {
        let req = make_request("POST", "/mcp", b"");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 400);
    }

    #[test]
    fn test_post_invalid_json() {
        let req = make_request("POST", "/mcp", b"not json{{{");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 400);
    }

    #[test]
    fn test_post_invalid_utf8() {
        let req = make_request("POST", "/mcp", &[0xFF, 0xFE, 0xFD]);
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 400);
    }

    // ── POST: origin rejection ──────────────────────────────────────

    #[test]
    fn test_post_blocked_origin() {
        let body = br#"{"jsonrpc":"2.0","method":"initialize","id":1}"#;
        let req = make_request_with_origin("POST", "/mcp", body, "https://evil.com");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 403);
    }

    #[test]
    fn test_post_allowed_origin() {
        let body = br#"{"jsonrpc":"2.0","method":"initialize","id":1}"#;
        let req = make_request_with_origin("POST", "/mcp", body, "http://localhost:8444");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 200);
    }

    // ── POST: valid JSON-RPC ────────────────────────────────────────

    #[test]
    fn test_post_single_request() {
        let body = br#"{"jsonrpc":"2.0","method":"initialize","id":1}"#;
        let req = make_request("POST", "/mcp", body);
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);

        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type, "application/json");

        // Check session header
        let session: Option<&String> = resp.extra_headers.iter()
            .find(|(k, _)| k == "X-MCP-Session")
            .map(|(_, v)| v);
        assert_eq!(session, Some(&"test-session-001".to_string()));

        // Parse response body
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["jsonrpc"], "2.0");
        assert!(body["result"]["serverInfo"].is_object());
    }

    #[test]
    fn test_post_notification() {
        // Notification: no "id" field
        let body = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let req = make_request("POST", "/mcp", body);
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 202);
    }

    #[test]
    fn test_post_unknown_method() {
        let body = br#"{"jsonrpc":"2.0","method":"bogus/method","id":42}"#;
        let req = make_request("POST", "/mcp", body);
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 200);

        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].is_object());
        assert_eq!(body["error"]["code"], -32601);
    }

    // ── POST: batch requests ────────────────────────────────────────

    #[test]
    fn test_post_batch_requests() {
        let body = br#"[
            {"jsonrpc":"2.0","method":"initialize","id":1},
            {"jsonrpc":"2.0","method":"tools/list","id":2}
        ]"#;
        let req = make_request("POST", "/mcp", body);
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);

        assert_eq!(resp.status, 200);
        let body: Vec<serde_json::Value> = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body.len(), 2);
    }

    #[test]
    fn test_post_batch_all_notifications() {
        let body = br#"[
            {"jsonrpc":"2.0","method":"notifications/initialized"},
            {"jsonrpc":"2.0","method":"notifications/cancelled"}
        ]"#;
        let req = make_request("POST", "/mcp", body);
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 202);
    }

    #[test]
    fn test_post_batch_empty() {
        let req = make_request("POST", "/mcp", b"[]");
        let handler = StubHandler::new();
        let resp = handle_mcp_http(&req, &handler);
        assert_eq!(resp.status, 400);
    }

    // ── Semaphore ───────────────────────────────────────────────────

    #[test]
    fn test_semaphore_acquire_release() {
        let sem = Semaphore::new(2);
        assert!(sem.try_acquire());
        assert!(sem.try_acquire());
        assert!(!sem.try_acquire()); // at capacity
        sem.release();
        assert!(sem.try_acquire()); // freed one slot
    }

    #[test]
    fn test_semaphore_release_underflow() {
        let sem = Semaphore::new(2);
        // Release without acquire should not underflow (saturating_sub)
        sem.release();
        assert!(sem.try_acquire());
        assert!(sem.try_acquire());
        assert!(!sem.try_acquire());
    }
}
