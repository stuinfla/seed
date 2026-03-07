//! Minimal HTTP/1.1 request parser and response builder.
//!
//! No external dependencies — works with std TcpStream or rustls StreamOwned.
//! Supports GET, POST, PUT, DELETE with JSON bodies.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};

// ── Request ──────────────────────────────────────────────────────────

#[derive(Debug)]
#[allow(dead_code)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    /// Remote peer address (e.g. "127.0.0.1:12345"), set after parsing.
    pub peer_addr: Option<String>,
    /// mTLS client certificate Common Name, if the client presented a valid cert.
    /// Set per-connection after TLS handshake. `None` when mTLS is not active
    /// or the client did not present a certificate.
    pub client_cn: Option<String>,
}

/// Parse an HTTP/1.1 request from a readable stream.
///
/// Returns `None` on connection close or malformed request line.
pub fn parse_request<R: Read>(stream: &mut R) -> Option<Request> {
    let mut reader = BufReader::new(stream);

    // Request line: "METHOD /path HTTP/1.1\r\n"
    let mut request_line = String::new();
    match reader.read_line(&mut request_line) {
        Ok(0) => return None, // Connection closed
        Err(_) => return None,
        _ => {}
    }

    let parts: Vec<&str> = request_line.trim().splitn(3, ' ').collect();
    if parts.len() < 2 {
        return None;
    }

    let method = parts[0].to_uppercase();
    let path = parts[1].to_string();

    // Headers (capped at 100 headers, 8KB per line, 32KB total)
    let mut headers = HashMap::new();
    let mut total_header_bytes: usize = 0;
    const MAX_HEADERS: usize = 100;
    const MAX_HEADER_LINE: usize = 8192;
    const MAX_TOTAL_HEADERS: usize = 32768;
    loop {
        if headers.len() >= MAX_HEADERS {
            return None; // Too many headers
        }
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Err(_) => break,
            _ => {}
        }
        if line.len() > MAX_HEADER_LINE {
            return None; // Header line too long
        }
        total_header_bytes += line.len();
        if total_header_bytes > MAX_TOTAL_HEADERS {
            return None; // Total headers too large
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break; // End of headers
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            headers.insert(key.trim().to_lowercase(), value.trim().to_string());
        }
    }

    // Body (if Content-Length present)
    // Firmware/upgrade endpoints need up to 16 MB; all others capped at 64 KB.
    let is_large_body_path = path.contains("/firmware/") || path.contains("/upgrade/");
    let max_body: usize = if is_large_body_path { 16 * 1024 * 1024 } else { 64 * 1024 };
    let body = if let Some(len_str) = headers.get("content-length") {
        if let Ok(len) = len_str.parse::<usize>() {
            let len = len.min(max_body);
            let mut body = vec![0u8; len];
            match reader.read_exact(&mut body) {
                Ok(_) => body,
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    Some(Request { method, path, headers, body, peer_addr: None, client_cn: None })
}

/// Check if the request wants keep-alive (HTTP/1.1 default is yes).
pub fn wants_keep_alive(req: &Request) -> bool {
    match req.headers.get("connection") {
        Some(v) => !v.eq_ignore_ascii_case("close"),
        None => true, // HTTP/1.1 default
    }
}

// ── Response ─────────────────────────────────────────────────────────

pub struct Response {
    pub status: u16,
    pub status_text: &'static str,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    pub extra_headers: Vec<(String, String)>,
}

impl Response {
    pub fn json(status: u16, body: &impl serde::Serialize) -> Self {
        let body = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            status_text: status_text(status),
            content_type: "application/json",
            body,
            extra_headers: Vec::new(),
        }
    }

    pub fn json_ok(body: &impl serde::Serialize) -> Self {
        Self::json(200, body)
    }

    pub fn error(status: u16, message: &str) -> Self {
        Self::json(status, &serde_json::json!({ "error": message }))
    }

    pub fn not_found() -> Self {
        Self::error(404, "not found")
    }

    /// Serialize to HTTP/1.1 wire format.
    pub fn to_bytes(&self, keep_alive: bool) -> Vec<u8> {
        let conn = if keep_alive { "keep-alive" } else { "close" };
        let mut resp = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, PUT, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\n",
            self.status, self.status_text, self.content_type, self.body.len(), conn
        );
        for (k, v) in &self.extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        let mut bytes = resp.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }

    /// Write the response to a stream with keep-alive support.
    pub fn write_to<W: Write>(&self, stream: &mut W) -> std::io::Result<()> {
        stream.write_all(&self.to_bytes(true))?;
        stream.flush()
    }

    /// Write the response to a stream, closing the connection after.
    pub fn write_to_close<W: Write>(&self, stream: &mut W) -> std::io::Result<()> {
        stream.write_all(&self.to_bytes(false))?;
        stream.flush()
    }
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}
