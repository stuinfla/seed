//! mDNS peer discovery for multi-seed clustering (ADR-040).
//!
//! Uses DNS-SD over mDNS (multicast UDP port 5353) to discover other
//! Cognitum seeds on the local network. Service type: `_cognitum._tcp.local`.
//!
//! Each seed advertises: device_id, IP, port, epoch, vector_count.
//!
//! Multicast requires real network interfaces, so all network code is gated
//! with `#[cfg(target_os = "linux")]`. Virtual mode returns an empty peer list.
//!
//! No external crate dependencies — implements minimal mDNS query/response parsing.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

// ── Types ────────────────────────────────────────────────────────────

/// A discovered peer seed on the local network.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSeed {
    pub device_id: String,
    pub ip: String,
    pub port: u16,
    pub epoch: u32,
    pub vector_count: u64,
    /// Timestamp (seconds since epoch) when this peer was last seen.
    pub last_seen: u64,
}

/// Shared state for peer discovery.
pub struct DiscoveryState {
    /// Known peers by device_id.
    pub peers: Mutex<HashMap<String, PeerSeed>>,
    /// Whether discovery is actively running (advertise_loop is up).
    pub active: std::sync::atomic::AtomicBool,
    /// Unix timestamp (seconds) of the last cluster auto-sync attempt.
    /// Zero if no sync has been attempted yet (cluster disabled or not started).
    pub last_sync_attempt: std::sync::atomic::AtomicU64,
}

impl DiscoveryState {
    pub fn new() -> Self {
        Self {
            peers: Mutex::new(HashMap::new()),
            active: std::sync::atomic::AtomicBool::new(false),
            last_sync_attempt: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Return a snapshot of currently known peers.
    pub fn list_peers(&self) -> Vec<PeerSeed> {
        let peers = self.peers.lock().unwrap_or_else(|p| p.into_inner());
        peers.values().cloned().collect()
    }

    /// Max tracked peers before rejecting new entries (prevent OOM via mDNS flood).
    const MAX_PEERS: usize = 64;

    /// Add or update a peer. Rejects new entries when at capacity (64 max).
    pub fn upsert_peer(&self, peer: PeerSeed) {
        // Validate port range — reject privileged ports to prevent abuse
        if peer.port > 0 && peer.port < 1024 {
            return; // Silently reject peers advertising privileged ports
        }
        let mut peers = self.peers.lock().unwrap_or_else(|p| p.into_inner());
        // Allow updates to existing peers, reject new ones at capacity
        if peers.len() >= Self::MAX_PEERS && !peers.contains_key(&peer.device_id) {
            return; // At capacity — silently drop
        }
        peers.insert(peer.device_id.clone(), peer);
    }

    /// Remove peers not seen within `max_age_secs`.
    pub fn prune_stale(&self, max_age_secs: u64) {
        let now = crate::rvf_bridge::now_secs();
        let mut peers = self.peers.lock().unwrap_or_else(|p| p.into_inner());
        peers.retain(|_, p| now.saturating_sub(p.last_seen) < max_age_secs);
    }
}

// ── mDNS constants ───────────────────────────────────────────────────

/// mDNS multicast group (IPv4).
#[cfg(target_os = "linux")]
const MDNS_MULTICAST_ADDR: &str = "224.0.0.251";

/// mDNS port.
#[cfg(target_os = "linux")]
const MDNS_PORT: u16 = 5353;

/// DNS-SD service name for cognitum seeds.
const SERVICE_TYPE: &str = "_cognitum._tcp.local";

// ── DNS wire format helpers (minimal subset) ─────────────────────────

/// Encode a DNS name as a sequence of length-prefixed labels.
fn encode_dns_name(name: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    for label in name.split('.') {
        if label.is_empty() { continue; }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0); // root label
    buf
}

/// Build a minimal mDNS query packet for PTR record of our service type.
fn build_mdns_query() -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64);
    // Header: ID=0, QR=0 (query), OPCODE=0, AA=0, TC=0, RD=0
    pkt.extend_from_slice(&[0, 0]); // ID
    pkt.extend_from_slice(&[0, 0]); // Flags: standard query
    pkt.extend_from_slice(&[0, 1]); // QDCOUNT = 1
    pkt.extend_from_slice(&[0, 0]); // ANCOUNT = 0
    pkt.extend_from_slice(&[0, 0]); // NSCOUNT = 0
    pkt.extend_from_slice(&[0, 0]); // ARCOUNT = 0

    // Question: SERVICE_TYPE, type=PTR (12), class=IN (1)
    pkt.extend_from_slice(&encode_dns_name(SERVICE_TYPE));
    pkt.extend_from_slice(&[0, 12]); // QTYPE = PTR
    pkt.extend_from_slice(&[0, 1]);  // QCLASS = IN
    pkt
}

/// Build an mDNS response advertising this seed's TXT record.
/// TXT record contains key=value pairs for device metadata.
fn build_mdns_response(device_id: &str, port: u16, epoch: u32, vector_count: u64) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(256);
    // Header: ID=0, QR=1 (response), AA=1, TC=0, RD=0
    pkt.extend_from_slice(&[0, 0]); // ID
    pkt.extend_from_slice(&[0x84, 0x00]); // Flags: QR=1, AA=1
    pkt.extend_from_slice(&[0, 0]); // QDCOUNT = 0
    pkt.extend_from_slice(&[0, 1]); // ANCOUNT = 1 (TXT record)
    pkt.extend_from_slice(&[0, 0]); // NSCOUNT = 0
    pkt.extend_from_slice(&[0, 0]); // ARCOUNT = 0

    // Answer: TXT record for our service
    let name = encode_dns_name(SERVICE_TYPE);
    pkt.extend_from_slice(&name);
    pkt.extend_from_slice(&[0, 16]); // QTYPE = TXT
    pkt.extend_from_slice(&[0x80, 1]); // QCLASS = IN | cache-flush
    pkt.extend_from_slice(&[0, 0, 0x0E, 0x10]); // TTL = 3600s

    // Build TXT record data: each entry is length-prefixed "key=value"
    let txt_entries = [
        format!("id={}", device_id),
        format!("port={}", port),
        format!("epoch={}", epoch),
        format!("vectors={}", vector_count),
    ];
    let mut txt_data = Vec::new();
    for entry in &txt_entries {
        let bytes = entry.as_bytes();
        if bytes.len() < 256 {
            txt_data.push(bytes.len() as u8);
            txt_data.extend_from_slice(bytes);
        }
    }

    // RDLENGTH + RDATA
    let rdlen = txt_data.len() as u16;
    pkt.extend_from_slice(&rdlen.to_be_bytes());
    pkt.extend_from_slice(&txt_data);

    pkt
}

/// Parse TXT record entries from an mDNS response packet.
/// Returns key=value pairs extracted from TXT records, plus the source IP.
fn parse_mdns_txt_records(packet: &[u8]) -> Vec<HashMap<String, String>> {
    let mut results = Vec::new();
    if packet.len() < 12 { return results; }

    // Check QR bit (response)
    if packet[2] & 0x80 == 0 { return results; } // Not a response

    // DNS header layout: ID(2) Flags(2) QDCOUNT(2) ANCOUNT(2) NSCOUNT(2) ARCOUNT(2)
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    let ancount = (u16::from_be_bytes([packet[6], packet[7]]) as usize).min(32); // Cap to prevent CPU exhaustion
    if ancount == 0 { return results; }

    // Skip header (12 bytes) and questions
    // For QR=1, QDCOUNT is typically 0; skip if present
    let mut pos = 12;
    for _ in 0..qdcount {
        pos = skip_dns_name(packet, pos);
        pos += 4; // QTYPE + QCLASS
        if pos >= packet.len() { return results; }
    }

    // Parse answer records
    for _ in 0..ancount {
        if pos >= packet.len() { break; }
        pos = skip_dns_name(packet, pos);
        if pos + 10 > packet.len() { break; }

        let rtype = u16::from_be_bytes([packet[pos], packet[pos + 1]]);
        // Skip RCLASS (2) + TTL (4)
        pos += 8;
        let rdlength = u16::from_be_bytes([packet[pos], packet[pos + 1]]) as usize;
        pos += 2;

        if rtype == 16 && pos + rdlength <= packet.len() {
            // TXT record — parse length-prefixed entries
            let mut map = HashMap::new();
            let end = pos + rdlength;
            while pos < end {
                let len = packet[pos] as usize;
                pos += 1;
                if pos + len > end { break; }
                let entry = String::from_utf8_lossy(&packet[pos..pos + len]);
                if let Some((key, val)) = entry.split_once('=') {
                    map.insert(key.to_string(), val.to_string());
                }
                pos += len;
            }
            if !map.is_empty() {
                results.push(map);
            }
        } else {
            pos += rdlength;
        }
    }

    results
}

/// Skip a DNS name (handles both inline labels and compression pointers).
fn skip_dns_name(packet: &[u8], mut pos: usize) -> usize {
    while pos < packet.len() {
        let len = packet[pos] as usize;
        if len == 0 {
            return pos + 1; // root label
        }
        if len & 0xC0 == 0xC0 {
            return pos + 2; // compression pointer
        }
        pos += 1 + len;
    }
    pos
}

// ── Linux mDNS implementation ────────────────────────────────────────

/// Discover peer seeds via mDNS multicast query.
///
/// Sends a single mDNS query for `_cognitum._tcp.local` PTR records and
/// collects responses within `timeout_ms`. Returns discovered peers.
#[cfg(target_os = "linux")]
pub fn discover_peers(timeout_ms: u64) -> Vec<PeerSeed> {
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::time::Duration;

    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[discovery] bind failed: {e}");
            return Vec::new();
        }
    };

    // Join multicast group
    let multicast = MDNS_MULTICAST_ADDR.parse::<Ipv4Addr>().unwrap();
    if socket.join_multicast_v4(&multicast, &Ipv4Addr::UNSPECIFIED).is_err() {
        eprintln!("[discovery] failed to join multicast group");
    }

    // Set timeout
    let timeout = Duration::from_millis(timeout_ms);
    let _ = socket.set_read_timeout(Some(timeout));

    // Send query
    let query = build_mdns_query();
    let dest: SocketAddr = format!("{}:{}", MDNS_MULTICAST_ADDR, MDNS_PORT).parse().unwrap();
    if let Err(e) = socket.send_to(&query, dest) {
        eprintln!("[discovery] send query failed: {e}");
        return Vec::new();
    }

    // Collect responses
    let mut peers = Vec::new();
    let mut buf = [0u8; 1500];
    let deadline = std::time::Instant::now() + timeout;

    while std::time::Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((n, src_addr)) => {
                let records = parse_mdns_txt_records(&buf[..n]);
                for map in records {
                    if let Some(device_id) = map.get("id") {
                        let port = map.get("port")
                            .and_then(|p| p.parse::<u16>().ok())
                            .unwrap_or(8443);
                        let epoch = map.get("epoch")
                            .and_then(|e| e.parse::<u32>().ok())
                            .unwrap_or(0);
                        let vector_count = map.get("vectors")
                            .and_then(|v| v.parse::<u64>().ok())
                            .unwrap_or(0);
                        peers.push(PeerSeed {
                            device_id: device_id.clone(),
                            ip: src_addr.ip().to_string(),
                            port,
                            epoch,
                            vector_count,
                            last_seen: crate::rvf_bridge::now_secs(),
                        });
                    }
                }
            }
            Err(_) => break, // Timeout or error
        }
    }

    // Leave multicast group
    let _ = socket.leave_multicast_v4(&multicast, &Ipv4Addr::UNSPECIFIED);

    peers
}

/// Advertise this seed by responding to mDNS queries.
///
/// Binds to the mDNS multicast port and responds to queries matching
/// our service type. Runs in a loop until `shutdown` is set.
#[cfg(target_os = "linux")]
pub fn advertise_loop(
    device_id: &str,
    port: u16,
    state: &DiscoveryState,
    store: &crate::rvf_bridge::SharedStore,
    shutdown: &std::sync::atomic::AtomicBool,
) {
    use std::net::{Ipv4Addr, UdpSocket};
    use std::time::Duration;

    let socket = match UdpSocket::bind(format!("0.0.0.0:{}", MDNS_PORT)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[discovery] bind mDNS port failed: {e} — another process may own port 5353");
            return;
        }
    };

    let multicast = MDNS_MULTICAST_ADDR.parse::<Ipv4Addr>().unwrap();
    if socket.join_multicast_v4(&multicast, &Ipv4Addr::UNSPECIFIED).is_err() {
        eprintln!("[discovery] failed to join multicast group for advertising");
        return;
    }

    let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
    state.active.store(true, std::sync::atomic::Ordering::Relaxed);
    eprintln!("[discovery] mDNS advertiser started on port {MDNS_PORT}");

    let mut buf = [0u8; 1500];
    let mut last_prune = std::time::Instant::now();
    while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
        // Prune stale peers every 30s regardless of recv activity
        if last_prune.elapsed().as_secs() >= 30 {
            state.prune_stale(300); // 5 minutes
            last_prune = std::time::Instant::now();
        }
        match socket.recv_from(&mut buf) {
            Ok((n, src_addr)) => {
                let packet = &buf[..n];
                // Check if this is a query (QR=0) for our service type
                if packet.len() >= 12 && packet[2] & 0x80 == 0 {
                    // It's a query — check if it mentions our service type
                    // Simple heuristic: if the packet contains "_cognitum" we respond
                    if packet_contains_service(packet) {
                        let store = store.read();
                        let status = store.status();
                        let response = build_mdns_response(
                            device_id,
                            port,
                            status.epoch,
                            status.total_vectors,
                        );
                        let _ = socket.send_to(&response, src_addr);
                    }
                } else if packet.len() >= 12 && packet[2] & 0x80 != 0 {
                    // It's a response — parse peer info
                    let records = parse_mdns_txt_records(packet);
                    for map in records {
                        if let Some(peer_id) = map.get("id") {
                            if peer_id == device_id { continue; } // Skip self
                            let peer_port = map.get("port")
                                .and_then(|p| p.parse::<u16>().ok())
                                .unwrap_or(8443);
                            let epoch = map.get("epoch")
                                .and_then(|e| e.parse::<u32>().ok())
                                .unwrap_or(0);
                            let vector_count = map.get("vectors")
                                .and_then(|v| v.parse::<u64>().ok())
                                .unwrap_or(0);
                            state.upsert_peer(PeerSeed {
                                device_id: peer_id.clone(),
                                ip: src_addr.ip().to_string(),
                                port: peer_port,
                                epoch,
                                vector_count,
                                last_seen: crate::rvf_bridge::now_secs(),
                            });
                        }
                    }
                }
            }
            Err(_) => {
                // Timeout — prune stale peers every cycle
                state.prune_stale(300); // 5 minutes
            }
        }
    }

    let _ = socket.leave_multicast_v4(&multicast, &Ipv4Addr::UNSPECIFIED);
    state.active.store(false, std::sync::atomic::Ordering::Relaxed);
    eprintln!("[discovery] mDNS advertiser stopped");
}

/// Check if a DNS packet's question section mentions our service type.
#[cfg(target_os = "linux")]
fn packet_contains_service(packet: &[u8]) -> bool {
    // Simple byte search for "_cognitum" in the packet
    let needle = b"_cognitum";
    packet.windows(needle.len()).any(|w| w == needle)
}

// ── Virtual mode stubs ───────────────────────────────────────────────

/// Virtual mode: returns empty peer list.
#[cfg(not(target_os = "linux"))]
pub fn discover_peers(_timeout_ms: u64) -> Vec<PeerSeed> {
    Vec::new()
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_dns_name() {
        let encoded = encode_dns_name("_cognitum._tcp.local");
        // Should be: 9 _cognitum 4 _tcp 5 local 0
        assert_eq!(encoded[0], 9);  // "_cognitum" is 9 chars
        assert_eq!(encoded[10], 4); // "_tcp" is 4 chars
        assert_eq!(encoded[15], 5); // "local" is 5 chars
        assert_eq!(*encoded.last().unwrap(), 0);
        assert_eq!(encoded.len(), 22); // 1+9 + 1+4 + 1+5 + 1 = 22
    }

    #[test]
    fn test_build_mdns_query() {
        let query = build_mdns_query();
        // Header is 12 bytes
        assert!(query.len() > 12);
        // QDCOUNT = 1
        assert_eq!(query[4], 0);
        assert_eq!(query[5], 1);
        // QR = 0 (query)
        assert_eq!(query[2] & 0x80, 0);
    }

    #[test]
    fn test_build_and_parse_mdns_response() {
        let response = build_mdns_response("test-device-123", 8443, 42, 10000);
        let records = parse_mdns_txt_records(&response);
        assert_eq!(records.len(), 1);
        let map = &records[0];
        assert_eq!(map.get("id").unwrap(), "test-device-123");
        assert_eq!(map.get("port").unwrap(), "8443");
        assert_eq!(map.get("epoch").unwrap(), "42");
        assert_eq!(map.get("vectors").unwrap(), "10000");
    }

    #[test]
    fn test_skip_dns_name_inline() {
        // Build a simple name: 3 "foo" 0
        let data = [3, b'f', b'o', b'o', 0, 0x00, 0x01];
        let pos = skip_dns_name(&data, 0);
        assert_eq!(pos, 5); // after the root label
    }

    #[test]
    fn test_skip_dns_name_compression() {
        // Compression pointer: 0xC0 0x0C
        let data = [0xC0, 0x0C, 0x00, 0x01];
        let pos = skip_dns_name(&data, 0);
        assert_eq!(pos, 2);
    }

    #[test]
    fn test_parse_empty_packet() {
        let records = parse_mdns_txt_records(&[]);
        assert!(records.is_empty());
    }

    #[test]
    fn test_parse_query_packet_returns_empty() {
        // QR=0 (query) should return empty
        let query = build_mdns_query();
        let records = parse_mdns_txt_records(&query);
        assert!(records.is_empty());
    }

    #[test]
    fn test_discovery_state_upsert_and_list() {
        let state = DiscoveryState::new();
        state.upsert_peer(PeerSeed {
            device_id: "peer-1".into(),
            ip: "192.168.1.10".into(),
            port: 8443,
            epoch: 5,
            vector_count: 100,
            last_seen: 1000,
        });
        state.upsert_peer(PeerSeed {
            device_id: "peer-2".into(),
            ip: "192.168.1.11".into(),
            port: 8443,
            epoch: 10,
            vector_count: 200,
            last_seen: 1000,
        });
        let peers = state.list_peers();
        assert_eq!(peers.len(), 2);
    }

    #[test]
    fn test_discovery_state_prune_stale() {
        let state = DiscoveryState::new();
        // Add a peer with old last_seen (0 = very old)
        state.upsert_peer(PeerSeed {
            device_id: "stale-peer".into(),
            ip: "192.168.1.99".into(),
            port: 8443,
            epoch: 0,
            vector_count: 0,
            last_seen: 0,
        });
        state.prune_stale(60);
        let peers = state.list_peers();
        assert!(peers.is_empty());
    }

    #[test]
    fn test_discover_peers_virtual() {
        // On non-Linux (or in test), should return empty
        #[cfg(not(target_os = "linux"))]
        {
            let peers = discover_peers(100);
            assert!(peers.is_empty());
        }
    }

    #[test]
    fn test_service_type_constant() {
        assert!(SERVICE_TYPE.contains("_cognitum"));
        assert!(SERVICE_TYPE.ends_with(".local"));
    }
}
