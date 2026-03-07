# ADR-048: Bearer Token Authentication for Cognitum Seed

| Field | Value |
|-------|-------|
| **Status** | Accepted |
| **Revision** | 2 |
| **Date** | 2026-02-24 |
| **Authors** | ruv, claude-flow |
| **Depends on** | ADR-038 (Cognitum Seed Appliance), ADR-047 (MCP Proxy) |

## Context

The Cognitum Seed uses a global boolean `paired` flag for authorization. Once any client pairs, ALL clients are authorized — there is no per-client identity, no revocation, and no way to distinguish between legitimate and rogue paired clients. The security audit (2026-02-24) identified this as SEC-011 (Medium).

### Current problems

1. **No client identity**: `is_authorized()` returns `paired.load(Relaxed)` — a single bit shared by all clients.
2. **No revocation**: Unpairing affects all clients, not just one.
3. **No audit trail**: Cannot attribute write operations to a specific client.
4. **Global unpair**: Any request to `DELETE /pair/{id}` unpairs the device for everyone.

### Design constraints

1. Must work in browsers (guide.html) without plugins or certificate installs.
2. Must work in curl, CLI tools, and MCP clients.
3. Must not require internet access or external auth providers.
4. Physical USB connection (169.254.42.1) is the trust anchor.
5. Minimal memory footprint — Pi Zero 2 W has 512 MB RAM.
6. Backward compatible — existing paired devices should continue working.

## Decision

Replace the global `paired` boolean with **per-client bearer tokens** issued during USB-mediated pairing.

### 1. Pairing Flow

```
1. Client opens pairing window:  POST /pair/window  (USB IP only)
2. Client pairs within window:   POST /pair {client_name: "my-laptop"}
3. Server generates 32-byte random token
4. Server stores {client_name, sha256(token), created_at} to clients.json
5. Server returns {token: "<base64url>", device_id, client_name}
6. Client stores token (localStorage in browser, env var in CLI)
```

### 2. Authentication

Every write request includes the token:

```
Authorization: Bearer <base64url-encoded-token>
```

Server extracts the token, computes `SHA-256(token)`, and looks up the hash in the client store. If found, the request is authorized and the `last_seen` timestamp is updated.

### 3. Token Properties

| Property | Value |
|----------|-------|
| Length | 32 bytes (256 bits) |
| Encoding | base64url (RFC 4648, no padding) |
| Storage (server) | SHA-256 hash only — raw token never stored |
| Storage (client) | localStorage (browser), env/file (CLI) |
| Lifetime | Permanent until revoked |
| Max clients | 16 (enforced) |

### 4. Endpoint Changes

| Endpoint | Change |
|----------|--------|
| `POST /pair` | Returns `{token, device_id, client_name}` |
| `DELETE /pair/{client_name}` | Requires Bearer token of the named client (self-unpair) |
| `GET /pair/clients` | Lists `{client_name, created_at, last_seen}` (no tokens) |
| `GET /pair/status` | Adds `client_count` field |
| All write endpoints | `is_authorized()` checks Bearer token instead of global flag |

### 5. Authorization Logic

```rust
fn is_authorized(&self, req: &Request) -> bool {
    // mTLS client cert is always sufficient
    if self.mtls_active && req.client_cn.is_some() {
        return true;
    }
    // Check Bearer token
    if let Some(token) = extract_bearer_token(req) {
        let hash = sha256(base64url_decode(token));
        return self.clients.read().iter().any(|c| c.token_hash == hash);
    }
    // Legacy: if device has clients and request is from USB, allow
    // (transitional — remove after all clients migrate to tokens)
    false
}
```

### 6. Backward Compatibility

- Devices with an existing `paired` file but no `clients.json` enter **legacy mode**: `is_authorized()` returns true for all requests (same as before).
- First token-based pair creates `clients.json` and exits legacy mode.
- The `paired` file is kept in sync: exists when `clients.len() > 0`.

### 7. Security Properties

| Property | Guarantee |
|----------|-----------|
| Physical presence required | Pairing window only opens from USB IP |
| Token secrecy | Server stores hash only; token shown once at pair time |
| Per-client revocation | Each client can only unpair itself |
| Brute force resistance | 256-bit token = 2^256 search space |
| No replay across devices | Token tied to device via SHA-256(token) storage |
| Rate limiting | Auth failures tracked per IP (existing) |

### 8. File Format

`/var/lib/cognitum/clients.json`:

```json
{
  "version": 1,
  "clients": [
    {
      "name": "my-laptop",
      "token_hash": "a1b2c3...",
      "created_at": 1740000000,
      "last_seen": 1740001000
    }
  ]
}
```

### 9. Implementation Plan

| Phase | Scope | Effort |
|-------|-------|--------|
| 1 | `PairedClient` struct, token generation, `clients.json` persistence | 1h |
| 2 | `is_authorized()` rewrite with Bearer token extraction | 30m |
| 3 | Pair/unpair/clients endpoints updated | 30m |
| 4 | Legacy mode for backward compat | 15m |
| 5 | guide.html: save token to localStorage, include in API calls | 30m |
| 6 | Tests: token gen, verify, multi-client, revocation, legacy | 30m |

## Consequences

### Positive

- **Per-client identity**: Each client is distinguishable by name and token hash.
- **Selective revocation**: Unpair one client without affecting others.
- **Audit trail**: `last_seen` tracks client activity.
- **Browser-friendly**: Bearer tokens work with `fetch()` and `XMLHttpRequest`.
- **CLI-friendly**: `curl -H "Authorization: Bearer ..."` — standard pattern.
- **MCP-compatible**: Token can be passed as header in Streamable HTTP.
- **Zero dependencies**: Uses existing `sha2` and `rand` crates.

### Negative

- **Token management burden**: User must save the token at pair time (mitigated by guide.html localStorage).
- **Lost token = re-pair**: No recovery mechanism (by design — physical presence required).

## Security Hardening (Rev 2, 2026-02-24)

Following a deep security review, several hardening improvements were applied to the bearer token authentication system:

### Fixes Applied

| Fix | Description | Severity |
|-----|-------------|----------|
| Constant-time token comparison | Replaced `==` with XOR-accumulator `constant_time_eq()` to prevent timing side-channel on hash comparison | CRITICAL |
| Atomic clients.json write | `persist_clients()` writes to `.tmp` then `fs::rename()` — prevents corruption on power loss | MEDIUM |
| Self-unpair only | Unpair uses `constant_time_eq` on caller's token hash — cannot remove other clients by name | HIGH |
| Rate limiter precision | Auth failure tracking checks response body for specific auth error messages instead of all 403s | MEDIUM |
| Legacy mode removed | Empty clients list now returns `false` (no universal access fallback) | HIGH |
| Pair window ordering | `AtomicU64` store uses `Release`, loads use `Acquire` — correct ordering on ARM multicore | MEDIUM |

### Validation

All fixes validated on live Pi Zero 2 W hardware:
- 376+ tests pass (cognitum-agent crate)
- Token generation, verification, and multi-client pairing confirmed working
- Rate limiter correctly ignores business 403s (e.g., `POST /pair/window` from non-localhost)
- Unpair correctly removes only the caller's own client entry
- file_size_bytes correctly reports store size after seccomp `statx` fix

## References

- [RFC 6750 — Bearer Token Usage](https://datatracker.ietf.org/doc/html/rfc6750)
- [RFC 4648 — Base64url Encoding](https://datatracker.ietf.org/doc/html/rfc4648#section-5)
- Security Audit 2026-02-24, finding SEC-011
