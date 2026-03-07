//! GCRA (Generic Cell Rate Algorithm) per-IP rate limiter.
//!
//! Three tiers:
//!   - Unpaired client:  10 req/s burst, 2 req/s sustained
//!   - Paired client:   100 req/s burst, 20 req/s sustained
//!   - Localhost:      1000 req/s burst, 200 req/s sustained
//!
//! Memory: 64 bytes per tracked IP, max 256 IPs = 16 KB.
//! Eviction: LRU — oldest entry removed when table is full.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// Max tracked IPs before eviction.
const MAX_CLIENTS: usize = 256;

/// Rate tier configuration.
#[derive(Clone, Copy)]
struct Tier {
    /// Minimum interval between requests (sustained rate = 1/emission_interval).
    emission_interval_us: u64,
    /// Maximum burst credit in microseconds.
    burst_tolerance_us: u64,
}

const TIER_UNPAIRED: Tier = Tier {
    emission_interval_us: 500_000,  // 2 req/s sustained
    burst_tolerance_us: 5_000_000,  // 10 burst (5s credit)
};

const TIER_PAIRED: Tier = Tier {
    emission_interval_us: 50_000,   // 20 req/s sustained
    burst_tolerance_us: 5_000_000,  // 100 burst (5s credit)
};

const TIER_LOCALHOST: Tier = Tier {
    emission_interval_us: 5_000,    // 200 req/s sustained
    burst_tolerance_us: 5_000_000,  // 1000 burst (5s credit)
};

/// Per-client GCRA state.
struct ClientState {
    /// Theoretical Arrival Time — when the next request is expected.
    tat: u64,
    /// Consecutive auth failures (for adaptive blocking).
    auth_failures: u32,
    /// Blocked until this timestamp (us since start).
    blocked_until: u64,
    /// Last seen timestamp (us since start) for LRU eviction.
    last_seen: u64,
}

/// Thread-safe GCRA rate limiter.
pub struct RateLimiter {
    start: Instant,
    clients: Mutex<HashMap<String, ClientState>>,
}

/// Result of a rate limit check.
pub enum RateCheck {
    /// Request allowed.
    Allowed,
    /// Rate limited — retry after this many microseconds.
    Limited { retry_after_us: u64 },
    /// Blocked due to auth failures — blocked for this many seconds.
    Blocked { blocked_secs: u64 },
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            clients: Mutex::new(HashMap::with_capacity(64)),
        }
    }

    /// Check whether a request from `ip` should be allowed.
    ///
    /// `is_paired`: whether the device is currently paired (allows higher rate).
    pub fn check(&self, ip: &str, is_paired: bool) -> RateCheck {
        let now_us = self.start.elapsed().as_micros() as u64;
        let tier = if is_localhost(ip) {
            TIER_LOCALHOST
        } else if is_paired {
            TIER_PAIRED
        } else {
            TIER_UNPAIRED
        };

        let mut clients = self.clients.lock().unwrap();

        // Evict oldest if at capacity
        if clients.len() >= MAX_CLIENTS && !clients.contains_key(ip) {
            let oldest_key = clients
                .iter()
                .min_by_key(|(_, v)| v.last_seen)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest_key {
                clients.remove(&key);
            }
        }

        let state = clients.entry(ip.to_string()).or_insert(ClientState {
            tat: 0,
            auth_failures: 0,
            blocked_until: 0,
            last_seen: now_us,
        });
        state.last_seen = now_us;

        // Check block
        if state.blocked_until > now_us {
            let remaining_secs = (state.blocked_until - now_us) / 1_000_000;
            return RateCheck::Blocked { blocked_secs: remaining_secs + 1 };
        } else if state.blocked_until > 0 {
            // Block expired — reset failure counter so client isn't immediately re-blocked
            state.auth_failures = 0;
            state.blocked_until = 0;
        }

        // GCRA: compute new TAT
        let new_tat = if state.tat > now_us {
            state.tat + tier.emission_interval_us
        } else {
            now_us + tier.emission_interval_us
        };

        // Check burst tolerance
        let limit = now_us + tier.burst_tolerance_us;
        if new_tat > limit {
            let retry_after_us = new_tat - limit;
            RateCheck::Limited { retry_after_us }
        } else {
            state.tat = new_tat;
            RateCheck::Allowed
        }
    }

    /// Record an authentication failure for `ip`.
    /// After 3 consecutive failures, blocks the IP for 5 minutes.
    pub fn record_auth_failure(&self, ip: &str) {
        let now_us = self.start.elapsed().as_micros() as u64;
        let mut clients = self.clients.lock().unwrap();

        let state = clients.entry(ip.to_string()).or_insert(ClientState {
            tat: 0,
            auth_failures: 0,
            blocked_until: 0,
            last_seen: now_us,
        });
        state.auth_failures += 1;
        state.last_seen = now_us;

        if state.auth_failures >= 3 {
            // Block for 5 minutes
            state.blocked_until = now_us + 300_000_000; // 300s
            eprintln!("[rate-limit] IP {ip} blocked for 5 min after {} auth failures", state.auth_failures);
        }
    }

    /// Clear auth failure count on successful auth.
    pub fn record_auth_success(&self, ip: &str) {
        let now_us = self.start.elapsed().as_micros() as u64;
        let mut clients = self.clients.lock().unwrap();
        if let Some(state) = clients.get_mut(ip) {
            state.auth_failures = 0;
            state.last_seen = now_us;
        }
    }

    /// Return stats for GET /security/status.
    pub fn stats(&self) -> (usize, u32) {
        let now_us = self.start.elapsed().as_micros() as u64;
        let clients = self.clients.lock().unwrap();
        let blocked = clients.values().filter(|c| c.blocked_until > now_us).count() as u32;
        (clients.len(), blocked)
    }
}

fn is_localhost(ip: &str) -> bool {
    ip.starts_with("127.") || ip == "::1" || ip.starts_with("169.254.42.1")
}

/// Extract IP (without port) from peer_addr string like "192.168.1.1:54321".
pub fn extract_ip(peer_addr: &str) -> &str {
    // Handle IPv6 bracket format: [::1]:port
    if peer_addr.starts_with('[') {
        if let Some(end) = peer_addr.find(']') {
            return &peer_addr[1..end];
        }
    }
    // IPv4: find last colon (port separator)
    if let Some(pos) = peer_addr.rfind(':') {
        // But only if what follows is a number (port), not part of IPv6
        let after = &peer_addr[pos + 1..];
        if after.chars().all(|c| c.is_ascii_digit()) {
            return &peer_addr[..pos];
        }
    }
    peer_addr
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_localhost_allowed_high_rate() {
        let rl = RateLimiter::new();
        for _ in 0..100 {
            match rl.check("127.0.0.1", false) {
                RateCheck::Allowed => {}
                _ => panic!("localhost should allow high burst"),
            }
        }
    }

    #[test]
    fn test_unpaired_rate_limit() {
        let rl = RateLimiter::new();
        let mut limited = false;
        // Fire 20 requests rapidly — should hit the 10-burst limit
        for _ in 0..20 {
            if let RateCheck::Limited { .. } = rl.check("192.168.1.100", false) {
                limited = true;
                break;
            }
        }
        assert!(limited, "should rate-limit unpaired client after burst");
    }

    #[test]
    fn test_paired_higher_limit() {
        let rl = RateLimiter::new();
        let mut count = 0;
        for _ in 0..50 {
            match rl.check("192.168.1.100", true) {
                RateCheck::Allowed => count += 1,
                _ => break,
            }
        }
        // Paired allows more burst than unpaired
        assert!(count >= 20, "paired should allow at least 20 burst, got {count}");
    }

    #[test]
    fn test_auth_failure_block() {
        let rl = RateLimiter::new();
        let ip = "10.0.0.1";
        rl.record_auth_failure(ip);
        rl.record_auth_failure(ip);
        rl.record_auth_failure(ip);
        match rl.check(ip, false) {
            RateCheck::Blocked { .. } => {}
            _ => panic!("should be blocked after 3 auth failures"),
        }
    }

    #[test]
    fn test_auth_success_clears() {
        let rl = RateLimiter::new();
        let ip = "10.0.0.2";
        rl.record_auth_failure(ip);
        rl.record_auth_failure(ip);
        rl.record_auth_success(ip);
        rl.record_auth_failure(ip); // only 1 since clear
        match rl.check(ip, false) {
            RateCheck::Allowed => {}
            RateCheck::Limited { .. } => {} // rate limit is ok, but NOT blocked
            RateCheck::Blocked { .. } => panic!("should not be blocked after success clear"),
        }
    }

    #[test]
    fn test_extract_ip_ipv4() {
        assert_eq!(extract_ip("192.168.1.1:54321"), "192.168.1.1");
    }

    #[test]
    fn test_extract_ip_ipv6() {
        assert_eq!(extract_ip("[::1]:8443"), "::1");
    }

    #[test]
    fn test_extract_ip_bare() {
        assert_eq!(extract_ip("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn test_block_expires_and_resets() {
        let rl = RateLimiter::new();
        let ip = "10.0.0.99";
        // Trigger block
        rl.record_auth_failure(ip);
        rl.record_auth_failure(ip);
        rl.record_auth_failure(ip);
        // Should be blocked
        match rl.check(ip, false) {
            RateCheck::Blocked { .. } => {}
            _ => panic!("should be blocked"),
        }
        // Manually expire the block by setting blocked_until to 1 (past value)
        {
            let mut clients = rl.clients.lock().unwrap();
            let state = clients.get_mut(ip).unwrap();
            state.blocked_until = 1; // expired (any past value)
        }
        // Should now be allowed (auth_failures reset on expired block check)
        match rl.check(ip, false) {
            RateCheck::Allowed => {}
            RateCheck::Limited { .. } => {} // rate limit ok
            RateCheck::Blocked { .. } => panic!("should NOT be blocked after expiry reset"),
        }
        // One more auth failure should NOT re-block (counter was reset)
        rl.record_auth_failure(ip);
        match rl.check(ip, false) {
            RateCheck::Blocked { .. } => panic!("should not re-block after just 1 failure"),
            _ => {}
        }
    }

    #[test]
    fn test_eviction_at_capacity() {
        let rl = RateLimiter::new();
        // Fill to capacity
        for i in 0..MAX_CLIENTS {
            rl.check(&format!("10.0.0.{}", i % 256), false);
        }
        // One more should evict
        let _ = rl.check("10.1.0.1", false);
        let (count, _) = rl.stats();
        assert!(count <= MAX_CLIENTS, "should not exceed {MAX_CLIENTS} entries");
    }

    #[test]
    fn test_stats() {
        let rl = RateLimiter::new();
        rl.check("1.2.3.4", false);
        rl.check("5.6.7.8", false);
        let (count, blocked) = rl.stats();
        assert_eq!(count, 2);
        assert_eq!(blocked, 0);
    }
}
