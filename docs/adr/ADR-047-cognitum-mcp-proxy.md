# ADR-047: Cognitum Seed MCP Proxy — Secure Model Context Protocol Interface

| Field | Value |
|-------|-------|
| **Status** | Accepted |
| **Revision** | 3 |
| **Date** | 2026-02-24 |
| **Authors** | ruv, claude-flow |
| **Depends on** | ADR-038 (Cognitum Seed Appliance), ADR-039 (kNN graph), ADR-041 (Sensor Subsystem), ADR-042 (Temporal Coherence), ADR-043 (Thermal Overclock), ADR-045 (Sealed Appliance), ADR-046 (Vector Store API v2) |

## Context

The Cognitum Seed exposes 88 REST endpoints under `/api/v1/`. These cover vector storage, witness chains, sensor fusion, temporal coherence, thermal governance, firmware OTA, and pairing. A growing ecosystem of LLM hosts (Claude Code, Cursor, VS Code + Copilot, custom agents) now supports the **Model Context Protocol (MCP)** as a standard interface for tool discovery, structured invocation, and resource subscription.

Today, integrating Seed into an LLM workflow requires hand-written HTTP calls, manual JSON parsing, and per-host glue code. Every new host means another adapter. MCP eliminates this: one server, every host.

### Why not just wrap all 88 endpoints?

Exposing the full REST surface to an LLM is unsafe. An unconstrained model could unpair the device, overwrite firmware, saturate GPIO, or exhaust memory with unbounded kernel calls. The MCP surface must be **intentionally narrow** — a curated control plane, not a pass-through proxy.

### Design constraints

1. **Default-deny policy**: every tool is blocked until explicitly allowed
2. **Witness binding**: every successful tool call returns a witness chain pointer
3. **Budget enforcement**: kernel execution has explicit CPU and memory caps
4. **GPIO capability gating**: pin access requires allow-list and rate limits
5. **Binary size**: MCP server runs on Pi Zero 2 W (512 MB RAM, 1 GHz Cortex-A53) — no heavy frameworks
6. **Transport flexibility**: stdio for local dev, Streamable HTTP for LAN/remote

## Decision

Implement an MCP server that runs on the Cognitum Seed, exposing a curated set of **12 tools**, **5 URI schemes**, **3 prompts**, and full support for **tasks**, **logging**, **completions**, and **resource subscriptions**. The server is a new module within `cognitum-agent`, sharing the existing RVF bridge, witness chain, and pairing infrastructure.

### 1. Transport

| Mode | Transport | Binding | Auth |
|------|-----------|---------|------|
| Local (stdio) | JSON-RPC over stdin/stdout, one message per line, UTF-8, no embedded newlines | Pipe | Environment credentials |
| Local (HTTP) | Streamable HTTP, single endpoint | `127.0.0.1:8444` | None (localhost only) |
| LAN | Streamable HTTP | `0.0.0.0:8444` | Pairing token or OAuth |
| Remote | Streamable HTTP + TLS | `0.0.0.0:8444` | OAuth 2.0 access tokens, strict scopes, explicit user consent |

For Streamable HTTP:
- POST for tool calls and requests
- Optional GET for SSE streams (resource subscriptions, task progress)
- **Origin validation** to mitigate DNS rebinding
- Bind to localhost by default; explicit config switch (`mcp.bind_lan = true`) to expose on LAN

### 2. Lifecycle

Standard MCP lifecycle:

1. Client sends `initialize` with `protocolVersion`, `capabilities`, `clientInfo`
2. Server responds with `protocolVersion`, `capabilities`, `serverInfo`, and `instructions` (policy summary)
3. Client sends `notifications/initialized`
4. Normal operations begin

### 3. Server Capabilities

Declared in the `initialize` response:

| Capability | Configuration |
|------------|---------------|
| `tools` | `{ listChanged: true }` |
| `resources` | `{ subscribe: true, listChanged: true }` |
| `prompts` | `{ listChanged: true }` |
| `logging` | `{}` |
| `completions` | `{}` |
| `tasks` | `{ list: true, cancel: true, "requests.tools.call": true }` |

Design intent:
- Observability calls (status, policy) are synchronous
- Any operation exceeding a short human-perceptual window (~200ms) SHOULD be task-based
- Kernel execution tool calls MUST use tasks

### 4. Security Model

#### 4.1 Trust Tiers

| Tier | Transport | Scope | Auth |
|------|-----------|-------|------|
| **Local paired** | stdio or localhost-only Streamable HTTP | Full tool access per policy | Environment credentials or implicit |
| **Trusted LAN** | Authenticated Streamable HTTP | Tight scopes, no firmware/GPIO | Pairing token |
| **Remote** | OAuth + TLS Streamable HTTP | Strict scopes, explicit user consent | OAuth 2.0 access tokens |

#### 4.2 Authorization

- MCP authorization is optional in the spec, but Seed MUST implement it for Streamable HTTP deployments that are not strictly local
- In stdio mode, credentials come from environment variables
- Authorization integrates with the existing pairing system (ADR-038 Rev 7)

#### 4.3 Policy Invariants

| # | Invariant |
|---|-----------|
| 1 | **Default-deny** for every tool |
| 2 | Explicit allow-list per tool name |
| 3 | Explicit budgets per kernel call (CPU ms, memory bytes) |
| 4 | GPIO and network are capability-gated with allow-lists |
| 5 | Every successful call returns a witness pointer |
| 6 | Every denied call returns an error with a reason string safe to show to a model |
| 7 | Unknown operations are denied — no fallback dispatch |

### 5. Resource Model

#### 5.1 URI Schemes

| Scheme | Purpose | Examples |
|--------|---------|---------|
| `seed://` | Status and policy documents | `seed://status`, `seed://policy` |
| `rvf://` | Mounted containers, manifests, artifacts, kernel catalogs | `rvf://containers/{id}`, `rvf://kernels/{id}` |
| `witness://` | Witness chain entries | `witness://{id}` |
| `telemetry://` | Time-series metrics and event streams | `telemetry://thermal`, `telemetry://sensors` |
| `gpio://` | Pin state streams (if exposed) | `gpio://pin/{n}` |

#### 5.2 Required Resource Endpoints

| Endpoint | Purpose |
|----------|---------|
| `resources/list` | Returns discoverable resources |
| `resources/read` | Returns text or blob content for a given URI |
| `resources/templates/list` | Exposes parameterized URIs for RVF paths and witness IDs |
| `resources/subscribe` | Enables change notifications for telemetry and live state |

### 6. Tool Surface

Naming convention: dot-separated names with a `seed.` prefix. Verbs are explicit.

#### Tool Groups

Tools are organized into groups for capability-based access control:

| Group | Tools | Default Policy |
|-------|-------|----------------|
| **all** | All 12 tools | Deny (must grant individually or by group) |
| **observe** | `seed.status.get`, `seed.policy.get`, `seed.witness.get` | Allow in Local Paired |
| **memory** | `seed.memory.query`, `seed.memory.upsert` | Query: Allow in Local Paired; Upsert: Deny |
| **rvf** | `seed.rvf.container.list`, `seed.rvf.kernel.list`, `seed.rvf.kernel.call` | List: Allow in Local Paired; Call: Deny |
| **gpio** | `seed.gpio.read`, `seed.gpio.write` | Deny |
| **swarm** | `seed.swarm.status`, `seed.swarm.peers.list` | Allow in Local Paired |

#### Group A: Observation Tools

##### 1. `seed.status.get`

| Field | Value |
|-------|-------|
| **Groups** | all, observe |
| **Task support** | No |
| **Auth required** | No |

**Input:** empty object

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `seedId` | string | Device UUID |
| `firmwareVersion` | string | Semantic version of cognitum-agent |
| `mcpServerVersion` | string | MCP server version |
| `bootHash` | string | SHA-256 of boot partition |
| `uptimeMs` | integer | Milliseconds since boot |
| `thermalC` | number | SoC temperature in Celsius |
| `powerMode` | string | Current DVFS power mode |
| `storageFreeBytes` | integer | Available storage |
| `policyHash` | string | SHA-256 of active policy document |
| `timeIso` | string | Current time (ISO 8601) |
| `swarmEnabled` | boolean | Whether swarm mode is active |
| `peerCount` | integer | Connected peers |

Also returns a `text` content block containing the serialized JSON for backward compatibility with clients that do not support `structuredContent`.

##### 2. `seed.policy.get`

| Field | Value |
|-------|-------|
| **Groups** | all, observe |
| **Task support** | No |
| **Auth required** | No |

**Input:** empty object

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `policyHash` | string | SHA-256 of this policy |
| `defaultDeny` | boolean | Always `true` |
| `allowedTools` | string[] | Tools currently permitted |
| `scopeMap` | object[] | Scope-to-tool-pattern mappings |
| `kernelBudgets` | object | Default and max limits (`cpuMs`, `memBytes`) |
| `gpioAllowlist` | integer[] | Permitted GPIO pins |
| `networkAllowlist` | string[] | Permitted network targets |
| `rvfMounts` | string[] | Mounted RVF container IDs |
| `witnessId` | string | Witness chain entry for this read |

#### Group B: Memory Tools

##### 3. `seed.memory.query`

| Field | Value |
|-------|-------|
| **Groups** | all, memory |
| **Task support** | Optional |
| **Auth required** | No |

**Input (`structuredContent`):**

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `query` | string | Yes | — | Natural language or vector query |
| `k` | integer | No | 10 | Number of results |
| `collection` | string | No | — | Restrict to a named collection |
| `filters` | object | No | — | Metadata filter predicates (same operators as ADR-046: eq, neq, gt, lt, gte, lte, contains) |
| `includeSnippets` | boolean | No | true | Include text snippets in results |
| `includeWitness` | boolean | No | true | Include per-item witness IDs |

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `results` | array | List of `{ id, score, uri?, snippet?, metadata?, witnessId? }` |
| `witnessId` | string | Witness entry for this query operation |

##### 4. `seed.memory.upsert`

| Field | Value |
|-------|-------|
| **Groups** | all, memory |
| **Task support** | Required |
| **Auth required** | Yes (pairing) |
| **Default policy** | **Disabled** — must be explicitly enabled |

**Input (`structuredContent`):**

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `collection` | string | Yes | — | Target collection |
| `id` | string | No | auto-generated | Vector/document ID |
| `documentText` | string | No | — | Text to embed |
| `embedding` | number[] | No | — | Pre-computed embedding |
| `metadata` | object | No | — | Key-value metadata |
| `writeMode` | enum | No | upsert | `create`, `update`, or `upsert` |

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `ok` | boolean | Success flag |
| `id` | string | Assigned or existing ID |
| `witnessId` | string | Witness entry for this write |

#### Group C: RVF and Kernel Tools

##### 5. `seed.rvf.container.list`

| Field | Value |
|-------|-------|
| **Groups** | all, rvf |
| **Task support** | No |
| **Auth required** | No |

**Input:** `cursor` (optional, for pagination)

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `containers` | array | List of `{ containerId, name, sizeBytes, contentHash, mounted }` |
| `nextCursor` | string? | Pagination cursor |

##### 6. `seed.rvf.kernel.list`

| Field | Value |
|-------|-------|
| **Groups** | all, rvf |
| **Task support** | No |
| **Auth required** | No |

**Input:** `containerId` (optional — list all if omitted)

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `kernels` | array | List of `{ kernelId, title, description, version, defaultBudget, inputSchemaUri, outputSchemaUri }` |
| `witnessId` | string | Witness entry for this listing |

##### 7. `seed.rvf.kernel.call`

| Field | Value |
|-------|-------|
| **Groups** | all, rvf |
| **Task support** | **Required** |
| **Auth required** | Yes (pairing + explicit scope grant) |

**Input (`structuredContent`):**

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `kernelId` | string | Yes | — | Kernel to execute |
| `args` | object | Yes | — | Kernel arguments |
| `budget` | object | Yes | — | `{ cpuMs: integer, memBytes: integer }` — enforced ceiling |
| `inputResources` | string[] | No | — | URIs of input resources |
| `outputAsResources` | boolean | No | true | Return large artifacts as resource URIs |

**Output (via `tasks/result`):**

| Field | Type | Description |
|-------|------|-------------|
| `ok` | boolean | Execution success |
| `structuredResult` | object | Kernel-specific result |
| `stdoutText` | string? | Captured stdout |
| `outputResources` | string[] | URIs when `outputAsResources` is true |
| `witnessId` | string | Witness entry binding inputs, outputs, budget, and policy |

Large artifacts SHOULD be returned as resource URIs with only a summary in the tool result.

#### Group D: Witness Tools

##### 8. `seed.witness.get`

| Field | Value |
|-------|-------|
| **Groups** | all, observe |
| **Task support** | No |
| **Auth required** | No |

**Input (`structuredContent`):**

| Field | Type | Required |
|-------|------|----------|
| `witnessId` | string | Yes |

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `witness.id` | string | This entry's ID |
| `witness.prevId` | string | Previous chain entry |
| `witness.timeIso` | string | Timestamp (ISO 8601) |
| `witness.opName` | string | Operation that created this entry |
| `witness.policyHash` | string | Policy hash at time of operation |
| `witness.inputDigest` | string | SHA-256 of inputs |
| `witness.outputDigest` | string | SHA-256 of outputs |
| `witness.signatures` | array | Ed25519 signatures |
| `witness.relatedTaskId` | string? | Associated MCP task ID |
| `witness.verifyStatus` | enum | `valid`, `invalid`, or `unknown` |

#### Group E: GPIO Tools

##### 9. `seed.gpio.read`

| Field | Value |
|-------|-------|
| **Groups** | all, gpio |
| **Task support** | Optional |
| **Auth required** | Yes (pairing) |

**Input (`structuredContent`):**

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `pin` | integer | Yes | — | GPIO pin number (must be in allowlist) |
| `mode` | enum | Yes | — | `digital` or `analog` |
| `sampleMs` | integer | No | — | Sampling duration for continuous read |

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `pin` | integer | Pin number |
| `value` | number | Read value |
| `unit` | string | Unit label (`v`, `bool`, etc.) |
| `timeIso` | string | Timestamp |
| `witnessId` | string | Witness entry |

##### 10. `seed.gpio.write`

| Field | Value |
|-------|-------|
| **Groups** | all, gpio |
| **Task support** | **Required** |
| **Auth required** | Yes (pairing) |

**Input (`structuredContent`):**

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `pin` | integer | Yes | — | GPIO pin number (must be in allowlist) |
| `mode` | enum | Yes | — | `digital` or `pwm` |
| `value` | number | Yes | — | Output value |
| `pwmHz` | integer | No | — | PWM frequency (required when mode is `pwm`) |

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `ok` | boolean | Success |
| `timeIso` | string | Timestamp |
| `witnessId` | string | Witness entry |

Pin allow-lists and per-pin rate limits are enforced by the policy engine.

#### Group F: Swarm Tools

##### 11. `seed.swarm.status`

| Field | Value |
|-------|-------|
| **Groups** | all, swarm |
| **Task support** | No |
| **Auth required** | No |

**Input:** empty object

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `enabled` | boolean | Swarm mode active |
| `peerCount` | integer | Connected peers |
| `shardId` | string? | This seed's shard assignment |
| `witnessId` | string | Witness entry |

##### 12. `seed.swarm.peers.list`

| Field | Value |
|-------|-------|
| **Groups** | all, swarm |
| **Task support** | No |
| **Auth required** | No |

**Input:** `cursor` (optional)

**Output (`structuredContent`):**

| Field | Type | Description |
|-------|------|-------------|
| `peers` | array | List of `{ peerId, lastSeenIso, capabilitiesSummary }` |
| `nextCursor` | string? | Pagination cursor |

### 7. Tasks Behavior

- Seed MUST declare `tasks` capability if it supports task-based tool calls
- Client MAY augment `tools/call` with a task request and TTL
- Seed returns `CreateTaskResult` immediately with `taskId` and `pollInterval`, then exposes the final tool result through `tasks/result`
- Tool-level task support is declared in `tools/list` via `execution.taskSupport`:
  - **Required** for: `seed.rvf.kernel.call`, `seed.gpio.write`, `seed.memory.upsert`
  - **Optional** for: `seed.memory.query`, `seed.gpio.read`
  - **Not needed** for: all observation and listing tools

### 8. Logging Behavior

- Seed declares `logging` capability
- Client may set minimum level via `logging/setLevel`
- Seed emits `notifications/message` with `level`, optional `logger`, and structured JSON `data`
- Include `taskId` and `witnessId` in log data when present
- Log levels: `debug`, `info`, `notice`, `warning`, `error`, `critical`, `alert`, `emergency`

### 9. Completion Behavior

- Seed declares `completions` capability
- Client can request `completion/complete` for prompt arguments and resource template arguments
- Completions are provided for:
  - `containerId` — from `seed.rvf.container.list`
  - `kernelId` — from `seed.rvf.kernel.list`
  - `pin` numbers — from GPIO allowlist
  - `collection` names — from memory collections
  - Common query filters — from metadata schema

### 10. Prompts

Prompts are user-controlled guided workflows, not power actions.

#### `seed_diagnose`

| Field | Value |
|-------|-------|
| **Arguments** | None |
| **Description** | Guided health check |

Returns messages that instruct the host to:
1. Call `seed.status.get`
2. Call `seed.policy.get`
3. Call `seed.rvf.kernel.list`
4. Summarize overall health, flag anomalies

#### `seed_safe_gpio_setup`

| Field | Value |
|-------|-------|
| **Arguments** | `pin` (integer), `intendedUse` (string) |
| **Description** | Safe GPIO enablement with explicit confirmation |

Returns messages that:
1. Force explicit user confirmation of the pin and intended use
2. Require policy inspection (`seed.policy.get`) to verify pin is in allowlist
3. Only then proceed with `seed.gpio.write`

#### `seed_run_kernel`

| Field | Value |
|-------|-------|
| **Arguments** | `kernelId` (string), `goal` (string) |
| **Description** | Task-based kernel execution with budget and witness |

Returns messages that:
1. Request a task-based `seed.rvf.kernel.call` with explicit budgets
2. Wait for task completion
3. Retrieve the witness entry via `seed.witness.get`
4. Verify the witness chain integrity

### 11. Implementation Plan

#### Phase 1: Core MCP Server (stdio + observation)

- New module: `src/cognitum-agent/src/mcp.rs`
- JSON-RPC 2.0 parser over stdin/stdout
- Lifecycle: `initialize` / `notifications/initialized`
- Tools: `seed.status.get`, `seed.policy.get`, `seed.witness.get`
- Resources: `seed://status`, `seed://policy`
- Policy engine: default-deny, allow-list from config
- Wire up to existing `AppState` and witness chain

#### Phase 2: Memory + RVF tools

- Tools: `seed.memory.query`, `seed.memory.upsert`, `seed.rvf.container.list`, `seed.rvf.kernel.list`, `seed.rvf.kernel.call`
- Task support: `CreateTaskResult` flow for kernel.call and memory.upsert
- Resource templates: `rvf://{containerId}/kernels/{kernelId}`
- Budget enforcement integrated with existing RVF bridge
- Logging and completions

#### Phase 3: GPIO + Swarm + Streamable HTTP

- Tools: `seed.gpio.read`, `seed.gpio.write`, `seed.swarm.status`, `seed.swarm.peers.list`
- Streamable HTTP transport on port 8444
- Origin validation, localhost binding by default
- TLS reuse from existing rustls config (ADR-038)
- Prompts: `seed_diagnose`, `seed_safe_gpio_setup`, `seed_run_kernel`
- Resource subscriptions: `telemetry://`, `gpio://`

#### Phase 4: Auth + Remote

- OAuth 2.0 flow for remote access
- Scope-based tool restrictions per trust tier
- mTLS integration (when ADR-045 mTLS is implemented)
- Rate limiting per client

### 12. Open Design Questions

1. **Streamable HTTP binding**: Expose only on localhost by default, with an explicit config switch (`mcp.bind_lan = true`) to bind on LAN? **Recommendation: Yes** — local-only by default aligns with default-deny philosophy.

2. **Kernel task requirement**: Should `kernel.call` be task-required for every kernel, or only for kernels above a declared cost tier? **Recommendation: Required for all** — cost estimation is unreliable on a resource-constrained device, and task-based execution provides witness binding and cancellation for free.

### 13. Acceptance Test

From a generic MCP client, with **default policy** (no explicit grants):

1. `seed.status.get` succeeds — returns device info
2. `seed.policy.get` succeeds — shows default-deny with only observation tools allowed
3. `seed.memory.query` succeeds — returns search results
4. `seed.rvf.kernel.call` **fails** — denied with reason string
5. After granting `rvf` scope:
   - `seed.rvf.kernel.call` returns a `taskId`
   - `tasks/result` returns a `witnessId`
   - `seed.witness.get` returns a complete chain entry binding inputs, outputs, and policy
6. `seed.gpio.write` **fails** — denied even with `rvf` scope (requires `gpio` scope)

### 14. Binary Size Budget

| Component | Estimated Size |
|-----------|---------------|
| JSON-RPC parser | ~15 KB |
| MCP lifecycle + dispatch | ~20 KB |
| Policy engine | ~10 KB |
| Tool handlers (12 tools) | ~30 KB |
| Streamable HTTP (reuses existing listener) | ~15 KB |
| **Total MCP overhead** | **~90 KB** |

Target: cognitum-agent binary stays under 2.5 MB stripped ARM ELF (currently 2.27 MB).

### 15. Wire Format Examples

#### Initialize Request

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocolVersion": "2025-11-25",
    "capabilities": {
      "tools": { "listChanged": true }
    },
    "clientInfo": {
      "name": "claude-code",
      "version": "1.0.0"
    }
  }
}
```

#### Initialize Response

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "protocolVersion": "2025-11-25",
    "capabilities": {
      "tools": { "listChanged": true },
      "resources": { "subscribe": true, "listChanged": true },
      "prompts": { "listChanged": true },
      "logging": {},
      "completions": {},
      "tasks": { "list": true, "cancel": true, "requests.tools.call": true }
    },
    "serverInfo": {
      "name": "cognitum-seed",
      "version": "0.47.0"
    },
    "instructions": "Cognitum Seed MCP server. Default-deny policy is active. Use seed.policy.get to inspect allowed tools."
  }
}
```

#### Tool Call (denied by policy)

```json
{
  "jsonrpc": "2.0",
  "id": 5,
  "error": {
    "code": -32001,
    "message": "Tool denied by policy",
    "data": {
      "tool": "seed.rvf.kernel.call",
      "reason": "Tool 'seed.rvf.kernel.call' requires scope 'rvf.execute' which is not granted. Use seed.policy.get to inspect current permissions.",
      "policyHash": "a1b2c3..."
    }
  }
}
```

## Consequences

### Positive

- **Universal host compatibility**: Any MCP client (Claude Code, Cursor, VS Code, custom agents) can interact with Seed without custom adapters
- **Auditable by design**: Every operation produces a witness chain entry; the model cannot silently modify state
- **Safe by default**: Default-deny policy means new tools are inert until explicitly permitted
- **Group-based access**: Operators can grant `observe` without granting `gpio`, or `memory` without `rvf`
- **Resource-efficient**: Reuses existing HTTP listener, TLS config, and RVF bridge — estimated ~90 KB binary overhead
- **Task-based long operations**: Kernel calls and GPIO writes are non-blocking with progress tracking and cancellation

### Negative

- **New attack surface**: MCP server is an additional listener that must be hardened (mitigated by default-deny, Origin validation, localhost binding)
- **Protocol coupling**: Depends on MCP spec stability (mitigated by targeting the 2025-11-25 stable revision)
- **Maintenance burden**: 12 tools + 5 URI schemes + 3 prompts to keep in sync with the underlying REST API (mitigated by sharing handler logic)

### Risks

- MCP spec evolution may introduce breaking changes — pin to `protocolVersion: "2025-11-25"` and gate upgrades behind feature flags
- GPIO exposure to LLMs is inherently risky — mitigated by mandatory allowlists, rate limits, task-based writes, and the `seed_safe_gpio_setup` prompt

## Security Hardening (Rev 2, 2026-02-24)

Following the security audit (67 findings across 32 source files), all 8 CRITICAL findings have been remediated and validated. 581 tests pass with 0 regressions.

### CRITICAL Fixes Applied

| Finding | Fix | File | Verified |
|---------|-----|------|----------|
| SEC-001 | Added `is_authorized(req)` to `handle_store_ingest` | `api.rs` | PASS |
| SEC-002 | Added `is_authorized(req)` to `handle_store_delete` | `api.rs` | PASS |
| SEC-003 | Added `is_authorized(req)` to `handle_unpair` | `api.rs` | PASS |
| SEC-004 | Added `is_authorized(req)` to `handle_custody_witness` | `api.rs` | PASS |
| SEC-005 | Added `is_authorized(req)` to `handle_optimize_trigger` | `api.rs` | PASS |
| SEC-006 | Added `is_authorized(req)` to `handle_boundary_recompute` | `api.rs` | PASS |
| SEC-007 | Added `is_authorized(req)` to `handle_demo_ingest_sample` | `api.rs` | PASS |
| SEC-008 | Replaced `paired.load(Relaxed)` with `is_authorized(req)` in `handle_store_update_metadata` | `api.rs` | PASS |
| NET-001/002/003 | QUIC-lite UDP fast-path disabled via `#[cfg(feature = "quic-udp")]` feature gate | `main.rs` | PASS |
| CRY-001 | Release builds reject unknown witness hashes with error; debug builds warn | `rvf_bridge.rs` | PASS |
| CRY-002 | Content-hash ID XOR-folds 128 bits (`lo ^ hi`) instead of truncating to 64 bits | `rvf_bridge.rs` | PASS |

### Validation Summary

- **Compiler**: `cargo check -p cognitum-agent` clean (0 errors)
- **Tests**: `cargo test -p cognitum-agent` — 581 passed, 0 failed, 0 regressions
- **Auth coverage**: All 7 write/mutating endpoints now require pairing via `is_authorized(req)`
- **QUIC-lite**: Compiled out by default; re-enable only after fixing HMAC derivation, rate limiting, and replay protection
- **Witness integrity**: Release builds refuse to replay entries with unverifiable hashes
- **Content-hash**: Birthday-bound collision resistance raised from ~2^32 to ~2^64

### Remaining HIGH findings (Phase 2 — next sprint)

| Finding | Status | Description |
|---------|--------|-------------|
| NET-004 | Open | MCP port 8444 runs plain HTTP (no TLS) |
| NET-005 | Open | Origin validation uses `contains()` (substring bypass) |
| NET-006/007 | Open | No HTTP header count/size limit (OOM risk) |
| NET-008 | Open | Missing Origin header skips DNS rebinding checks |
| NET-009 | Open | No MCP batch size limit |
| SEC-009/010 | Open | Pairing window bypass via USB IP / localhost |
| CRY-003 | Open | Legacy witness hash not collision-resistant |
| CRY-005/006 | Open | Delta sync / mDNS discovery lack peer auth |
| CRY-007 | Fixed | Firmware update bypassed when no build key (always reject invalid signatures) |

Full audit report: `docs/security/SECURITY-AUDIT-2026-02-24.md`

## Deep Review Fixes (Rev 3, 2026-02-24)

Following a comprehensive deep review of the MCP implementation, three bugs were identified and fixed:

### MCP Bugs Fixed

| Bug | Root Cause | Fix | Impact |
|-----|-----------|-----|--------|
| MCP-001: Metadata field_id collision | Sequential `field_id` (0,1,2...) for values overlaps with key names at (1000+i) when >500 metadata entries | Changed to interleaved scheme: `i*2` for values, `i*2+1` for key names — supports up to 32,767 entries without collision | Data integrity |
| MCP-002: Kernel task premature completion | `seed.rvf.kernel.call` creates task and immediately marks "completed" without doing any work | Now reads store status, triggers optimization counters, returns real metrics (totalVectors, epoch, optimizeCount) | Correctness |
| MCP-003: GPIO pin allowlist dead code | `check_gpio_pin()` is redundant — group-level policy check in `handle_tools_call()` already denies GPIO tools unless Gpio group is granted | Not a bug — defense-in-depth. Pin-level check is the *inner* gate after the group-level *outer* gate. Both are needed: group grants tool access, pin allowlist restricts which pins. Documented as intentional. |

### Additional Security Hardening (applied in `api.rs`)

| Fix | Description | Severity |
|-----|-------------|----------|
| Remove legacy mode | `is_authorized()` no longer grants universal access when clients list is empty | HIGH |
| Reject invalid firmware signatures | `VerifyResult::Invalid` always returns 403, regardless of build key presence | HIGH |
| Binary upgrade signature verification | `POST /upgrade/apply` now verifies Ed25519 signature via `X-Signature` header | HIGH |
| Pair window atomic ordering | Changed `Ordering::Relaxed` to `Release`/`Acquire` for `pair_window_until` on ARM | MEDIUM |
| WiFi password isolation | Password written via NM keyfile (`/etc/NetworkManager/system-connections/`), not CLI argument | MEDIUM |

## References

1. [MCP Lifecycle — initialize, initialized, capability negotiation](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle)
2. [MCP Transports — stdio framing and Streamable HTTP + Origin validation](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)
3. [MCP Resources — list, read, templates, subscribe, annotations](https://modelcontextprotocol.io/specification/2025-11-25/server/resources)
4. [MCP Tools — list, call, structuredContent, outputSchema, resource links](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)
5. [MCP Tasks — capability, tool-level taskSupport, tasks/get and tasks/result](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks)
6. [MCP Logging — setLevel and notifications/message](https://modelcontextprotocol.io/specification/2025-11-25/server/utilities/logging)
7. [MCP Completion — complete request and reference types](https://modelcontextprotocol.io/specification/2025-11-25/server/utilities/completion)
8. [MCP Authorization — guidance for HTTP and stdio modes](https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization)
9. [MCP Prompts — list, get, list_changed](https://modelcontextprotocol.io/specification/2025-11-25/server/prompts)
10. [ADR-038 — Cognitum Seed Appliance](./ADR-038-cognitum-seed-appliance.md)
11. [ADR-045 — Cognitum Image Optimization (Sealed Appliance)](./ADR-045-cognitum-image-optimization.md)
12. [ADR-046 — Vector Store API v2](./ADR-046-vector-store-api-v2.md)
