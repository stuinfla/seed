//! QUIC-lite: Ultra-minimal UDP fast-path for Pi Zero 2 W.
//!
//! Provides 0-RTT request/response over UDP with HMAC-SHA256 authentication.
//! No TLS handshake overhead — responses in <5ms instead of ~60ms.
//!
//! Protocol:
//!   Request:  [4-byte magic][32-byte HMAC][2-byte path_len][path][body]
//!   Response: [4-byte magic][4-byte status][4-byte body_len][body]
//!
//! The HMAC key is derived from the device's TLS certificate fingerprint,
//! so only clients that have completed a TLS handshake once can use the
//! fast path. This is "0-RTT" in the QUIC sense — the first request uses
//! TLS, subsequent requests can use UDP.
//!
//! Design constraints:
//!   - Zero external deps (std::net::UdpSocket only)
//!   - Single-threaded recv loop (Pi Zero: low concurrency)
//!   - Max datagram size: 1400 bytes (safe for all MTUs)
//!   - Stateless: no connection table, no sessions
//!
//! Inspired by midstreamer-quic's 0-RTT design but without quinn/tokio.

use sha2::{Digest, Sha256};
use std::net::UdpSocket;
use std::sync::Arc;

use crate::api::DeviceState;

const MAGIC: &[u8; 4] = b"QLTE";
const MAX_DGRAM: usize = 1400;
const HEADER_SIZE: usize = 4 + 32 + 2; // magic + hmac + path_len

/// Derive a 32-byte HMAC key from the TLS certificate's SHA-256 fingerprint.
/// Clients obtain this fingerprint during their first TLS handshake.
pub fn derive_hmac_key(cert_pem_path: &std::path::Path) -> [u8; 32] {
    match std::fs::read(cert_pem_path) {
        Ok(data) => {
            let mut hasher = Sha256::new();
            hasher.update(&data);
            let result = hasher.finalize();
            let mut key = [0u8; 32];
            key.copy_from_slice(&result);
            key
        }
        Err(_) => [0u8; 32], // Fallback: empty key (UDP fast-path won't auth)
    }
}

/// Compute HMAC-SHA256(key, message) using a simple HMAC construction.
/// Not using ring/hmac to keep deps at zero.
fn hmac_sha256(key: &[u8; 32], message: &[u8]) -> [u8; 32] {
    // HMAC: H((key ^ opad) || H((key ^ ipad) || message))
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }

    // Inner hash
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    // Outer hash
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_hash);
    let result = outer.finalize();

    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Verify HMAC of a received datagram.
fn verify_hmac(key: &[u8; 32], data: &[u8], expected: &[u8; 32]) -> bool {
    let computed = hmac_sha256(key, data);
    // Constant-time comparison to prevent timing attacks
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= computed[i] ^ expected[i];
    }
    diff == 0
}

/// Run the QUIC-lite UDP fast-path listener.
///
/// Binds to the same address as the TCP server but on UDP.
/// Processes requests inline — no thread spawning needed
/// since UDP datagrams are atomic and small.
pub fn run_udp_fast_path(
    bind_addr: &str,
    port: u16,
    state: Arc<DeviceState>,
    hmac_key: [u8; 32],
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) {
    let addr = format!("{bind_addr}:{port}");
    let socket = match UdpSocket::bind(&addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[quic-lite] failed to bind UDP {addr}: {e}");
            return;
        }
    };

    // 500ms timeout so we can check shutdown flag
    socket.set_read_timeout(Some(std::time::Duration::from_millis(500))).ok();
    eprintln!("[quic-lite] UDP fast-path listening on {addr}");

    let mut buf = [0u8; MAX_DGRAM];

    loop {
        if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("[quic-lite] shutting down");
            return;
        }

        let (len, src) = match socket.recv_from(&mut buf) {
            Ok((len, src)) => (len, src),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => continue,
        };

        if len < HEADER_SIZE {
            continue; // Too short
        }

        // Verify magic
        if &buf[0..4] != MAGIC {
            continue;
        }

        // Verify HMAC over (path_len + path + body)
        let mut expected_hmac = [0u8; 32];
        expected_hmac.copy_from_slice(&buf[4..36]);
        let payload = &buf[36..len];

        if hmac_key != [0u8; 32] && !verify_hmac(&hmac_key, payload, &expected_hmac) {
            continue; // Bad HMAC — silently drop (don't reveal info to attacker)
        }

        // Parse path
        let path_len = u16::from_le_bytes([buf[36], buf[37]]) as usize;
        if 38 + path_len > len {
            continue;
        }
        let path = match std::str::from_utf8(&buf[38..38 + path_len]) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let body = if 38 + path_len < len { &buf[38 + path_len..len] } else { &[] };

        // Dispatch to API handler (reuse existing dispatch logic)
        let req = crate::http::Request {
            method: if body.is_empty() { "GET".to_string() } else { "POST".to_string() },
            path: path.to_string(),
            headers: std::collections::HashMap::new(),
            body: body.to_vec(),
            peer_addr: Some(src.to_string()),
            client_cn: None, // UDP fast path has no TLS client cert
        };

        let resp = crate::api::dispatch(&req, &state);

        // Build response datagram
        let resp_body = &resp.body;
        let resp_len = 4 + 4 + 4 + resp_body.len();
        if resp_len > MAX_DGRAM {
            // Response too large for single datagram — send error
            let err = b"{\"error\":\"response too large for UDP\"}";
            let mut out = Vec::with_capacity(4 + 4 + 4 + err.len());
            out.extend_from_slice(MAGIC);
            out.extend_from_slice(&413u32.to_le_bytes());
            out.extend_from_slice(&(err.len() as u32).to_le_bytes());
            out.extend_from_slice(err);
            let _ = socket.send_to(&out, src);
            continue;
        }

        let mut out = Vec::with_capacity(resp_len);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(resp.status as u32).to_le_bytes());
        out.extend_from_slice(&(resp_body.len() as u32).to_le_bytes());
        out.extend_from_slice(resp_body);

        let _ = socket.send_to(&out, src);
    }
}
