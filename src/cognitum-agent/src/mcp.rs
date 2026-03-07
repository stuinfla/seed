//! MCP (Model Context Protocol) server for the Cognitum Seed agent.
//!
//! Implements the JSON-RPC 2.0 protocol over stdio (stdin/stdout), exposing
//! 12 tools, 4 resource URIs, and 3 prompts. Default-deny policy engine
//! controls access by tool group: Observe, Memory, Rvf, Gpio, Swarm.
//!
//! Designed for sync-only operation (no tokio) — blocks on stdin line reads,
//! writes JSON-RPC responses to stdout. Shares the agent's `DeviceState` via
//! `Arc` for thread-safe access to the vector store and device identity.

use crate::api::DeviceState;
use crate::rvf_bridge;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

// ── JSON-RPC 2.0 types ─────────────────────────────────────────────

/// Incoming JSON-RPC 2.0 request.
#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    /// Must be "2.0".
    pub jsonrpc: String,
    /// Request ID (number, string, or null). None for notifications.
    pub id: Option<serde_json::Value>,
    /// Method name (e.g. "initialize", "tools/call").
    pub method: String,
    /// Method parameters. Defaults to `null` if omitted.
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Outgoing JSON-RPC 2.0 response.
#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    /// Always "2.0".
    pub jsonrpc: String,
    /// Echoed request ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<serde_json::Value>,
    /// Success result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Error object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Serialize, Clone)]
pub struct JsonRpcError {
    /// Error code (negative for protocol errors).
    pub code: i32,
    /// Human-readable message.
    pub message: String,
    /// Optional structured data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl JsonRpcResponse {
    fn ok(id: Option<serde_json::Value>, result: serde_json::Value) -> Self {
        Self { jsonrpc: "2.0".into(), id, result: Some(result), error: None }
    }

    fn err(id: Option<serde_json::Value>, error: JsonRpcError) -> Self {
        Self { jsonrpc: "2.0".into(), id, result: None, error: Some(error) }
    }
}

// ── MCP protocol constants ──────────────────────────────────────────

const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const MCP_SERVER_NAME: &str = "cognitum-seed";
const MCP_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

// JSON-RPC error codes
const ERR_PARSE: i32 = -32700;
const ERR_INVALID_REQUEST: i32 = -32600;
const ERR_METHOD_NOT_FOUND: i32 = -32601;
const ERR_INVALID_PARAMS: i32 = -32602;
const ERR_POLICY_DENIED: i32 = -32001;
const ERR_NOT_INITIALIZED: i32 = -32002;

// ── Tool group policy ───────────────────────────────────────────────

/// Tool groups for capability-based access control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolGroup {
    /// All tools (super-group).
    All,
    /// Read-only observation: status, policy, witness.
    Observe,
    /// Vector memory: query, upsert.
    Memory,
    /// RVF container and kernel operations.
    Rvf,
    /// GPIO pin read/write.
    Gpio,
    /// Multi-seed swarm status and peer listing.
    Swarm,
}

/// Map a tool name to its required group.
fn tool_group(name: &str) -> Option<ToolGroup> {
    match name {
        "seed.status.get" | "seed.policy.get" | "seed.witness.get" => Some(ToolGroup::Observe),
        "seed.memory.query" | "seed.memory.upsert" => Some(ToolGroup::Memory),
        "seed.rvf.container.list" | "seed.rvf.kernel.list" | "seed.rvf.kernel.call" => {
            Some(ToolGroup::Rvf)
        }
        "seed.gpio.read" | "seed.gpio.write" => Some(ToolGroup::Gpio),
        "seed.swarm.status" | "seed.swarm.peers.list" => Some(ToolGroup::Swarm),
        _ => None,
    }
}

/// String name for a tool group.
fn group_name(g: &ToolGroup) -> &'static str {
    match g {
        ToolGroup::All => "all", ToolGroup::Observe => "observe", ToolGroup::Memory => "memory",
        ToolGroup::Rvf => "rvf", ToolGroup::Gpio => "gpio", ToolGroup::Swarm => "swarm",
    }
}

/// All 12 tool names in canonical order.
const ALL_TOOLS: &[&str] = &[
    "seed.status.get",
    "seed.policy.get",
    "seed.witness.get",
    "seed.memory.query",
    "seed.memory.upsert",
    "seed.rvf.container.list",
    "seed.rvf.kernel.list",
    "seed.rvf.kernel.call",
    "seed.gpio.read",
    "seed.gpio.write",
    "seed.swarm.status",
    "seed.swarm.peers.list",
];

/// MCP policy: default-deny with explicit allow-list.
///
/// Controls which tools a connected MCP client may invoke. Tools are
/// grouped by capability; granting a group enables all tools in it.
pub struct McpPolicy {
    /// Allowed tool names (exact match override).
    allowed_tools: HashSet<String>,
    /// Allowed groups.
    allowed_groups: HashSet<ToolGroup>,
    /// Maximum CPU milliseconds per tool invocation.
    pub max_cpu_ms: u64,
    /// Maximum memory bytes per tool invocation.
    pub max_mem_bytes: u64,
    /// GPIO pin allowlist (empty = no pins allowed).
    pub gpio_pins: Vec<u32>,
}

impl McpPolicy {
    /// Default local policy: only Observe and Memory groups allowed.
    /// GPIO, Rvf kernel.call, and Swarm are denied by default.
    pub fn default_local() -> Self {
        let mut groups = HashSet::new();
        groups.insert(ToolGroup::Observe);
        groups.insert(ToolGroup::Memory);
        Self {
            allowed_tools: HashSet::new(),
            allowed_groups: groups,
            max_cpu_ms: 5000,
            max_mem_bytes: 64 * 1024 * 1024, // 64 MB
            gpio_pins: Vec::new(),
        }
    }

    /// Check if a tool is allowed by policy.
    pub fn is_tool_allowed(&self, tool_name: &str) -> bool {
        if self.allowed_groups.contains(&ToolGroup::All) {
            return true;
        }
        if self.allowed_tools.contains(tool_name) {
            return true;
        }
        if let Some(group) = tool_group(tool_name) {
            self.allowed_groups.contains(&group)
        } else {
            false
        }
    }

    /// Compute SHA-256 digest of the serialized policy for attestation.
    pub fn policy_hash(&self) -> String {
        let mut hasher = Sha256::new();
        let mut gn: Vec<&str> = self.allowed_groups.iter().map(group_name).collect();
        gn.sort();
        for g in &gn { hasher.update(g.as_bytes()); }
        let mut tn: Vec<&str> = self.allowed_tools.iter().map(|s| s.as_str()).collect();
        tn.sort();
        for t in &tn { hasher.update(t.as_bytes()); }
        hasher.update(self.max_cpu_ms.to_le_bytes());
        hasher.update(self.max_mem_bytes.to_le_bytes());
        for &pin in &self.gpio_pins { hasher.update(pin.to_le_bytes()); }
        hex_encode(&hasher.finalize())
    }

    /// Grant a tool group.
    pub fn grant_group(&mut self, group: ToolGroup) { self.allowed_groups.insert(group); }

    /// Revoke a tool group.
    pub fn revoke_group(&mut self, group: ToolGroup) { self.allowed_groups.remove(&group); }

    /// Return a JSON representation of the current policy.
    fn to_json(&self) -> serde_json::Value {
        let groups: Vec<&str> = self.allowed_groups.iter().map(group_name).collect();
        let tools: Vec<&str> = self.allowed_tools.iter().map(|s| s.as_str()).collect();
        serde_json::json!({"allowedGroups":groups,"allowedTools":tools,"maxCpuMs":self.max_cpu_ms,"maxMemBytes":self.max_mem_bytes,"gpioPins":self.gpio_pins,"policyHash":self.policy_hash()})
    }
}

// ── Task manager ────────────────────────────────────────────────────

/// Status of an in-flight MCP task.
#[derive(Debug, Clone)]
pub enum TaskStatus { Running, Completed, Failed(String), Cancelled }

impl TaskStatus {
    fn as_str(&self) -> &str {
        match self { Self::Running => "running", Self::Completed => "completed", Self::Failed(_) => "failed", Self::Cancelled => "cancelled" }
    }
}

/// In-flight MCP task for long-running operations.
pub struct McpTask {
    pub id: String,
    pub tool_name: String,
    pub created_at: std::time::Instant,
    pub status: TaskStatus,
    pub result: Option<serde_json::Value>,
}

/// Manages in-flight MCP tasks.
pub struct TaskManager {
    tasks: Mutex<HashMap<String, McpTask>>,
    next_id: AtomicU64,
}

impl TaskManager {
    /// Create a new empty task manager.
    pub fn new() -> Self {
        Self {
            tasks: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    /// Create a new task and return its ID.
    pub fn create_task(&self, tool_name: &str) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("task-{seq}");
        let task = McpTask {
            id: id.clone(),
            tool_name: tool_name.to_string(),
            created_at: std::time::Instant::now(),
            status: TaskStatus::Running,
            result: None,
        };
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        tasks.insert(id.clone(), task);
        id
    }

    /// Mark a task as completed with a result value.
    pub fn complete_task(&self, id: &str, result: serde_json::Value) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(task) = tasks.get_mut(id) {
            task.status = TaskStatus::Completed;
            task.result = Some(result);
        }
    }

    /// Mark a task as failed.
    pub fn fail_task(&self, id: &str, error: String) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(task) = tasks.get_mut(id) {
            task.status = TaskStatus::Failed(error);
        }
    }

    /// Cancel a running task. Returns true if it was running and is now cancelled.
    pub fn cancel_task(&self, id: &str) -> bool {
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(task) = tasks.get_mut(id) {
            if matches!(task.status, TaskStatus::Running) {
                task.status = TaskStatus::Cancelled;
                return true;
            }
        }
        false
    }

    /// Get a task's status and result.
    pub fn get_task(&self, id: &str) -> Option<(TaskStatus, Option<serde_json::Value>)> {
        let tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        tasks
            .get(id)
            .map(|t| (t.status.clone(), t.result.clone()))
    }

    /// List all tasks as (id, tool_name, status_str).
    pub fn list_tasks(&self) -> Vec<(String, String, String)> {
        let tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        tasks
            .values()
            .map(|t| {
                (
                    t.id.clone(),
                    t.tool_name.clone(),
                    t.status.as_str().to_string(),
                )
            })
            .collect()
    }
}

// ── MCP Server ──────────────────────────────────────────────────────

/// MCP server state. Wraps DeviceState and adds MCP-specific state.
///
/// Thread-safe — all mutable state protected by atomics or mutexes.
/// Designed to be shared via `Arc` across the stdio loop and any
/// spawned task threads.
pub struct McpServer {
    /// Shared device state (store, identity, sensors, etc.).
    pub state: Arc<DeviceState>,
    /// Access control policy.
    pub policy: Mutex<McpPolicy>,
    /// In-flight task manager.
    pub tasks: TaskManager,
    /// Whether the initialize handshake has completed.
    initialized: AtomicBool,
    /// Current log level (stored but not actively filtered).
    log_level: Mutex<String>,
    /// Resource subscriptions (URI -> subscribed flag).
    subscriptions: Mutex<HashSet<String>>,
    /// Unique session identifier (UUID-like, generated at construction).
    session_id: String,
}

impl McpServer {
    /// Create a new MCP server wrapping the given device state.
    pub fn new(state: Arc<DeviceState>) -> Self {
        // Generate a simple session ID from device_id + timestamp
        let session_id = {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let mut hasher = Sha256::new();
            hasher.update(state.device_id.as_bytes());
            hasher.update(ts.to_le_bytes());
            let hash = hasher.finalize();
            format!("mcp-{}", hex_encode(&hash[..8]))
        };
        Self {
            state,
            policy: Mutex::new(McpPolicy::default_local()),
            tasks: TaskManager::new(),
            initialized: AtomicBool::new(false),
            log_level: Mutex::new("info".into()),
            subscriptions: Mutex::new(HashSet::new()),
            session_id,
        }
    }

    /// Get the MCP session identifier.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Run the stdio MCP server loop.
    ///
    /// Reads newline-delimited JSON-RPC from stdin, writes responses to stdout.
    /// Blocks until EOF on stdin or an I/O error.
    pub fn run_stdio(&self) -> std::io::Result<()> {
        use std::io::{BufRead, BufReader, Write};
        let stdin = std::io::stdin();
        let reader = BufReader::new(stdin.lock());
        let stdout = std::io::stdout();
        let mut out = stdout.lock();

        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }

            let req: JsonRpcRequest = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    let resp = JsonRpcResponse::err(
                        None,
                        JsonRpcError {
                            code: ERR_PARSE,
                            message: format!("Parse error: {e}"),
                            data: None,
                        },
                    );
                    serde_json::to_writer(&mut out, &resp)?;
                    out.write_all(b"\n")?;
                    out.flush()?;
                    continue;
                }
            };

            // Notifications (no id) don't get responses per JSON-RPC 2.0
            let is_notification = req.id.is_none();
            let response = self.handle_request(&req);

            if !is_notification {
                if let Some(resp) = response {
                    serde_json::to_writer(&mut out, &resp)?;
                    out.write_all(b"\n")?;
                    out.flush()?;
                }
            }
        }
        Ok(())
    }

    /// Dispatch a JSON-RPC request to the appropriate handler.
    ///
    /// Returns `None` for notifications that need no response.
    pub fn handle_request(&self, req: &JsonRpcRequest) -> Option<JsonRpcResponse> {
        // Validate jsonrpc version
        if req.jsonrpc != "2.0" {
            return Some(JsonRpcResponse::err(
                req.id.clone(),
                JsonRpcError {
                    code: ERR_INVALID_REQUEST,
                    message: "jsonrpc must be \"2.0\"".into(),
                    data: None,
                },
            ));
        }

        match req.method.as_str() {
            // Lifecycle — always allowed
            "initialize" => Some(self.handle_initialize(req)),
            "notifications/initialized" => {
                self.initialized.store(true, Ordering::Release);
                None // notification — no response
            }

            // All other methods require initialization
            _ => {
                if !self.initialized.load(Ordering::Acquire) {
                    return Some(JsonRpcResponse::err(
                        req.id.clone(),
                        JsonRpcError {
                            code: ERR_NOT_INITIALIZED,
                            message: "Server not initialized. Send 'initialize' first.".into(),
                            data: None,
                        },
                    ));
                }
                self.dispatch_method(req)
            }
        }
    }

    /// Dispatch initialized methods.
    fn dispatch_method(&self, req: &JsonRpcRequest) -> Option<JsonRpcResponse> {
        let result = match req.method.as_str() {
            "tools/list" => Ok(self.handle_tools_list()),
            "tools/call" => self.handle_tools_call(&req.params),
            "resources/list" => Ok(self.handle_resources_list()),
            "resources/read" => self.handle_resources_read(&req.params),
            "resources/templates/list" => Ok(self.handle_resource_templates_list()),
            "resources/subscribe" => self.handle_resources_subscribe(&req.params),
            "prompts/list" => Ok(self.handle_prompts_list()),
            "prompts/get" => self.handle_prompts_get(&req.params),
            "tasks/list" => Ok(self.handle_tasks_list()),
            "tasks/get" => self.handle_tasks_get(&req.params),
            "tasks/cancel" => self.handle_tasks_cancel(&req.params),
            "logging/setLevel" => {
                if let Some(level) = req.params.get("level").and_then(|v| v.as_str()) {
                    *self.log_level.lock().unwrap_or_else(|p| p.into_inner()) =
                        level.to_string();
                }
                Ok(serde_json::json!({}))
            }
            "completion/complete" => self.handle_completion(&req.params),
            _ => Err(JsonRpcError {
                code: ERR_METHOD_NOT_FOUND,
                message: format!("Method not found: {}", req.method),
                data: None,
            }),
        };

        Some(match result {
            Ok(value) => JsonRpcResponse::ok(req.id.clone(), value),
            Err(e) => JsonRpcResponse::err(req.id.clone(), e),
        })
    }

    // ── initialize ──────────────────────────────────────────────────

    fn handle_initialize(&self, req: &JsonRpcRequest) -> JsonRpcResponse {
        // Validate client protocol version if provided
        let _client_version = req
            .params
            .get("protocolVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        JsonRpcResponse::ok(
            req.id.clone(),
            serde_json::json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": true, "listChanged": false },
                    "prompts": { "listChanged": false },
                    "logging": {},
                    "tasks": { "list": true, "get": true, "cancel": true },
                    "completion": {},
                },
                "serverInfo": {
                    "name": MCP_SERVER_NAME,
                    "version": MCP_SERVER_VERSION,
                },
            }),
        )
    }

    // ── tools/list ──────────────────────────────────────────────────

    fn handle_tools_list(&self) -> serde_json::Value {
        let empty = serde_json::json!({"type":"object","properties":{},"additionalProperties":false});
        let limit_schema = serde_json::json!({"type":"object","properties":{"limit":{"type":"integer","minimum":1,"maximum":100}},"additionalProperties":false});
        serde_json::json!({"tools": [
            tool_schema("seed.status.get", "Get device status: uptime, vectors, epoch, pairing.", &empty, false),
            tool_schema("seed.policy.get", "Get current MCP access policy, groups, limits, hash.", &empty, false),
            tool_schema("seed.witness.get", "Get witness chain head, depth, epoch; optionally verify.", &serde_json::json!({"type":"object","properties":{"verify":{"type":"boolean"}},"additionalProperties":false}), false),
            tool_schema("seed.memory.query", "Query vector store: k nearest neighbors.", &serde_json::json!({"type":"object","properties":{"query":{"type":"array","items":{"type":"number"}},"k":{"type":"integer","minimum":1,"maximum":100},"collection":{"type":"string"}},"required":["query","k"],"additionalProperties":false}), false),
            tool_schema("seed.memory.upsert", "Ingest vector with metadata (async task).", &serde_json::json!({"type":"object","properties":{"id":{"type":"integer"},"embedding":{"type":"array","items":{"type":"number"}},"metadata":{"type":"object"},"collection":{"type":"string"},"dedup":{"type":"boolean"}},"required":["embedding"],"additionalProperties":false}), true),
            tool_schema("seed.rvf.container.list", "List RVF containers on this seed.", &limit_schema, false),
            tool_schema("seed.rvf.kernel.list", "List available RVF optimization kernels.", &serde_json::json!({"type":"object","properties":{"containerId":{"type":"string"}},"additionalProperties":false}), false),
            tool_schema("seed.rvf.kernel.call", "Invoke RVF kernel (async task).", &serde_json::json!({"type":"object","properties":{"kernelId":{"type":"string"},"params":{"type":"object"}},"additionalProperties":false}), true),
            tool_schema("seed.gpio.read", "Read GPIO pin value.", &serde_json::json!({"type":"object","properties":{"pin":{"type":"integer","minimum":0}},"required":["pin"],"additionalProperties":false}), false),
            tool_schema("seed.gpio.write", "Write GPIO pin value (async task).", &serde_json::json!({"type":"object","properties":{"pin":{"type":"integer","minimum":0},"value":{"type":"integer","minimum":0,"maximum":1}},"required":["pin","value"],"additionalProperties":false}), true),
            tool_schema("seed.swarm.status", "Get swarm status: peer count, discovery, epoch.", &empty, false),
            tool_schema("seed.swarm.peers.list", "List discovered peer seeds.", &limit_schema, false),
        ]})
    }

    // ── tools/call ──────────────────────────────────────────────────

    fn handle_tools_call(
        &self,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JsonRpcError {
                code: ERR_INVALID_PARAMS,
                message: "Missing 'name' in tools/call params".into(),
                data: None,
            })?;

        let args = params.get("arguments").cloned().unwrap_or(serde_json::json!({}));

        // Check policy
        {
            let policy = self.policy.lock().unwrap_or_else(|p| p.into_inner());
            if !policy.is_tool_allowed(name) {
                return Err(JsonRpcError {
                    code: ERR_POLICY_DENIED,
                    message: "Tool denied by policy".into(),
                    data: Some(serde_json::json!({
                        "tool": name,
                        "reason": format!("Tool '{}' requires a scope that is not granted. Use seed.policy.get to inspect permissions.", name),
                        "policyHash": policy.policy_hash(),
                    })),
                });
            }
        }

        self.dispatch_tool(name, &args)
    }

    fn dispatch_tool(
        &self,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        match name {
            "seed.status.get" => self.tool_status_get(),
            "seed.policy.get" => self.tool_policy_get(),
            "seed.witness.get" => self.tool_witness_get(args),
            "seed.memory.query" => self.tool_memory_query(args),
            "seed.memory.upsert" => self.tool_memory_upsert(args),
            "seed.rvf.container.list" => self.tool_rvf_container_list(args),
            "seed.rvf.kernel.list" => self.tool_rvf_kernel_list(args),
            "seed.rvf.kernel.call" => self.tool_rvf_kernel_call(args),
            "seed.gpio.read" => self.tool_gpio_read(args),
            "seed.gpio.write" => self.tool_gpio_write(args),
            "seed.swarm.status" => self.tool_swarm_status(),
            "seed.swarm.peers.list" => self.tool_swarm_peers_list(args),
            _ => Err(JsonRpcError {
                code: ERR_METHOD_NOT_FOUND,
                message: format!("Unknown tool: {name}"),
                data: None,
            }),
        }
    }

    // ── Tool implementations ────────────────────────────────────────

    fn tool_status_get(&self) -> Result<serde_json::Value, JsonRpcError> {
        let store = self.state.store.read();
        let status = store.status();
        let body = serde_json::json!({
            "deviceId": self.state.device_id,
            "uptimeSecs": self.state.uptime_secs(),
            "epoch": status.epoch,
            "totalVectors": status.total_vectors,
            "deletedVectors": status.deleted_vectors,
            "fileSizeBytes": status.file_size_bytes,
            "dimension": status.dimension,
            "witnessChainLength": status.witness_chain_length,
            "paired": self.state.paired.load(Ordering::Relaxed),
            "roles": ["custody", "optimizer", "delivery"],
        });
        Ok(tool_content(&body))
    }

    fn tool_policy_get(&self) -> Result<serde_json::Value, JsonRpcError> {
        let policy = self.policy.lock().unwrap_or_else(|p| p.into_inner());
        let store = self.state.store.read();
        let body = serde_json::json!({
            "policy": policy.to_json(),
            "witnessHead": rvf_bridge::hex(&store.witness_head()),
            "epoch": store.epoch(),
        });
        Ok(tool_content(&body))
    }

    fn tool_witness_get(
        &self,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let verify = args.get("verify").and_then(|v| v.as_bool()).unwrap_or(false);
        let store = self.state.store.read();
        let status = store.status();
        let head = rvf_bridge::hex(&store.witness_head());

        let mut body = serde_json::json!({
            "headHash": head,
            "depth": status.witness_chain_length,
            "epoch": status.epoch,
        });

        if verify {
            match store.verify_chain() {
                Ok(verified_head) => {
                    let head_matches = verified_head == store.witness_head();
                    body["verified"] = serde_json::json!(true);
                    body["headMatches"] = serde_json::json!(head_matches);
                    body["verifiedHead"] = serde_json::json!(rvf_bridge::hex(&verified_head));
                }
                Err(e) => {
                    body["verified"] = serde_json::json!(false);
                    body["verifyError"] = serde_json::json!(e);
                }
            }
        }
        Ok(tool_content(&body))
    }

    fn tool_memory_query(&self, args: &serde_json::Value) -> Result<serde_json::Value, JsonRpcError> {
        let query_vec = parse_f32_array(args, "query")?;
        let k = args.get("k").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
        let store = self.state.store.read();
        let results = store.query(&query_vec, k).map_err(|e| JsonRpcError {
            code: ERR_INVALID_PARAMS, message: format!("Query error: {e}"), data: None,
        })?;
        let items: Vec<serde_json::Value> = results.iter()
            .map(|r| serde_json::json!({"id":r.id,"distance":r.distance,"metadata":r.metadata}))
            .collect();
        Ok(tool_content(&serde_json::json!({"results":items,"count":items.len(),"k":k})))
    }

    fn tool_memory_upsert(&self, args: &serde_json::Value) -> Result<serde_json::Value, JsonRpcError> {
        let embedding: Vec<f32> = parse_f32_array(args, "embedding")?;
        let dedup = args.get("dedup").and_then(|v| v.as_bool()).unwrap_or(false);
        let meta = if let Some(obj) = args.get("metadata").and_then(|v| v.as_object()) {
            let mut entries = Vec::new();
            for (i, (key, val)) in obj.iter().enumerate() {
                let mv = if let Some(s) = val.as_str() { rvf_bridge::MetadataValue::String(s.into()) }
                    else if let Some(n) = val.as_f64() { rvf_bridge::MetadataValue::F64(n) }
                    else { rvf_bridge::MetadataValue::String(val.to_string()) };
                let base_id = (i as u16) * 2;
                entries.push(rvf_bridge::MetadataEntry { field_id: base_id, value: mv });
                entries.push(rvf_bridge::MetadataEntry { field_id: base_id + 1, value: rvf_bridge::MetadataValue::String(key.clone()) });
            }
            entries
        } else { Vec::new() };

        let task_id = self.tasks.create_task("seed.memory.upsert");
        let mut store = self.state.store.write();
        // ADR-049 Tier 1: proof-gated MCP ingest
        let result = match crate::verified::verified_dim_check(store.dimension() as u32, &embedding) {
            Ok((proof_id, attestation)) => {
                if dedup {
                    store.store_pattern_content_hash_verified(&embedding, meta, proof_id, &attestation)
                } else {
                    store.store_pattern_verified(&embedding, meta, proof_id, &attestation)
                }
            }
            Err(e) => Err(e),
        };
        drop(store);
        match result {
            Ok(id) => {
                self.tasks.complete_task(&task_id, serde_json::json!({"vectorId":id,"status":"ingested"}));
                Ok(serde_json::json!({"content":[{"type":"text","text":serde_json::to_string(&serde_json::json!({"taskId":&task_id,"vectorId":id,"status":"completed"})).unwrap_or_default()}],"isTask":true,"taskId":task_id}))
            }
            Err(e) => {
                self.tasks.fail_task(&task_id, e.clone());
                Err(JsonRpcError { code: ERR_INVALID_PARAMS, message: format!("Ingest error: {e}"), data: Some(serde_json::json!({"taskId":task_id})) })
            }
        }
    }

    fn tool_rvf_container_list(&self, args: &serde_json::Value) -> Result<serde_json::Value, JsonRpcError> {
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
        let s = self.state.store.read().status();
        let c = vec![serde_json::json!({"id":self.state.device_id,"name":"local-rvf-store","epoch":s.epoch,"totalVectors":s.total_vectors,"dimension":s.dimension,"fileSizeBytes":s.file_size_bytes})];
        Ok(tool_content(&serde_json::json!({"containers":&c[..limit.min(c.len())],"count":c.len()})))
    }

    fn tool_rvf_kernel_list(&self, _args: &serde_json::Value) -> Result<serde_json::Value, JsonRpcError> {
        Ok(tool_content(&serde_json::json!({"kernels":[{"id":"optimize","name":"Vector Optimization","description":"Triggers compaction and boundary analysis.","containerId":self.state.device_id,"parameters":{"type":"object","properties":{}}}],"count":1})))
    }

    fn tool_rvf_kernel_call(&self, _args: &serde_json::Value) -> Result<serde_json::Value, JsonRpcError> {
        let task_id = self.tasks.create_task("seed.rvf.kernel.call");

        // Trigger optimization: compact store to reclaim tombstoned entries
        self.state.last_optimize.store(rvf_bridge::now_secs(), Ordering::Relaxed);
        let count = self.state.optimize_count.fetch_add(1, Ordering::Relaxed) + 1;

        let mut store = self.state.store.write();
        let compact_result = store.compact();
        let status = store.status();
        drop(store);

        let result = match compact_result {
            Ok(cr) => serde_json::json!({
                "status": "completed",
                "kernel": "optimize",
                "optimizeCount": count,
                "totalVectors": status.total_vectors,
                "epoch": status.epoch,
                "reclaimedBytes": cr.reclaimed_bytes,
                "vectorsCompacted": cr.vectors_compacted,
            }),
            Err(e) => serde_json::json!({
                "status": "completed",
                "kernel": "optimize",
                "optimizeCount": count,
                "totalVectors": status.total_vectors,
                "epoch": status.epoch,
                "compactionError": e,
            }),
        };

        self.tasks.complete_task(&task_id, result.clone());
        Ok(serde_json::json!({"content":[{"type":"text","text":serde_json::to_string(&result).unwrap_or_default()}],"isTask":true,"taskId":task_id}))
    }

    fn check_gpio_pin(&self, pin: u32) -> Result<(), JsonRpcError> {
        let policy = self.policy.lock().unwrap_or_else(|p| p.into_inner());
        if !policy.gpio_pins.contains(&pin) {
            return Err(JsonRpcError { code: ERR_POLICY_DENIED, message: format!("GPIO pin {pin} not in allowlist"),
                data: Some(serde_json::json!({"pin":pin,"allowedPins":policy.gpio_pins})) });
        }
        Ok(())
    }

    fn tool_gpio_read(&self, args: &serde_json::Value) -> Result<serde_json::Value, JsonRpcError> {
        let pin = require_u64(args, "pin")? as u32;
        self.check_gpio_pin(pin)?;
        let value = if cfg!(target_os = "linux") { read_gpio_sysfs(pin).unwrap_or(0) } else { 0 };
        Ok(tool_content(&serde_json::json!({"pin":pin,"value":value})))
    }

    fn tool_gpio_write(&self, args: &serde_json::Value) -> Result<serde_json::Value, JsonRpcError> {
        let pin = require_u64(args, "pin")? as u32;
        let value = require_u64(args, "value")? as u8;
        self.check_gpio_pin(pin)?;
        if cfg!(target_os = "linux") { let _ = write_gpio_sysfs(pin, value); }
        Ok(tool_content(&serde_json::json!({"pin":pin,"value":value,"written":true})))
    }

    fn tool_swarm_status(&self) -> Result<serde_json::Value, JsonRpcError> {
        let pc = self.state.discovery_state.peers.lock().unwrap_or_else(|p| p.into_inner()).len();
        let store = self.state.store.read();
        Ok(tool_content(&serde_json::json!({"deviceId":self.state.device_id,"peerCount":pc,
            "discoveryActive":self.state.discovery_state.active.load(Ordering::Relaxed),
            "epoch":store.epoch(),"totalVectors":store.status().total_vectors,"uptimeSecs":self.state.uptime_secs()})))
    }

    fn tool_swarm_peers_list(&self, args: &serde_json::Value) -> Result<serde_json::Value, JsonRpcError> {
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
        let items: Vec<serde_json::Value> = self.state.discovery_state.list_peers().iter().take(limit)
            .map(|p| serde_json::json!({"deviceId":p.device_id,"ip":p.ip,"port":p.port,"epoch":p.epoch,"vectorCount":p.vector_count,"lastSeen":p.last_seen}))
            .collect();
        Ok(tool_content(&serde_json::json!({"peers":items,"count":items.len()})))
    }

    // ── resources ───────────────────────────────────────────────────

    fn handle_resources_list(&self) -> serde_json::Value {
        let did = &self.state.device_id;
        let r = |scheme, path, name, desc| serde_json::json!({"uri":format!("{scheme}://{did}/{path}"),"name":name,"description":desc,"mimeType":"application/json"});
        serde_json::json!({"resources": [
            r("seed", "status", "Device Status", "Real-time device status and metrics."),
            r("rvf", "store", "RVF Vector Store", "Vector store: epoch, vectors, dimension."),
            r("witness", "chain", "Witness Chain", "Tamper-evident witness chain head and depth."),
            r("telemetry", "thermal", "Thermal Telemetry", "Thermal governor state and temperature."),
        ]})
    }

    fn handle_resources_read(
        &self,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let uri = params
            .get("uri")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JsonRpcError {
                code: ERR_INVALID_PARAMS,
                message: "Missing 'uri' parameter".into(),
                data: None,
            })?;

        let content = if uri.starts_with("seed://") && uri.contains("/status") {
            let s = self.state.store.read().status();
            serde_json::json!({"deviceId":self.state.device_id,"uptimeSecs":self.state.uptime_secs(),"epoch":s.epoch,"totalVectors":s.total_vectors,"paired":self.state.paired.load(Ordering::Relaxed)})
        } else if uri.starts_with("rvf://") && uri.contains("/store") {
            let s = self.state.store.read().status();
            serde_json::json!({"epoch":s.epoch,"totalVectors":s.total_vectors,"deletedVectors":s.deleted_vectors,"dimension":s.dimension,"fileSizeBytes":s.file_size_bytes})
        } else if uri.starts_with("witness://") && uri.contains("/chain") {
            let store = self.state.store.read();
            let s = store.status();
            serde_json::json!({"headHash":rvf_bridge::hex(&store.witness_head()),"depth":s.witness_chain_length,"epoch":s.epoch})
        } else if uri.starts_with("telemetry://") && uri.contains("/thermal") {
            serde_json::json!({"available":self.state.overclock_state.is_some(),"note":"Use seed.status.get for thermal data."})
        } else {
            return Err(JsonRpcError { code: ERR_INVALID_PARAMS, message: format!("Unknown resource URI: {uri}"), data: None });
        };
        Ok(serde_json::json!({"contents":[{"uri":uri,"mimeType":"application/json","text":serde_json::to_string(&content).unwrap_or_default()}]}))
    }

    fn handle_resource_templates_list(&self) -> serde_json::Value {
        serde_json::json!({"resourceTemplates": [
            {"uriTemplate":"seed://{deviceId}/status","name":"Device Status","description":"Status by device ID."},
            {"uriTemplate":"rvf://{deviceId}/store","name":"RVF Store","description":"Vector store by device ID."},
            {"uriTemplate":"witness://{deviceId}/chain","name":"Witness Chain","description":"Witness chain by device ID."},
        ]})
    }

    fn handle_resources_subscribe(
        &self,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let uri = params
            .get("uri")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JsonRpcError {
                code: ERR_INVALID_PARAMS,
                message: "Missing 'uri' parameter".into(),
                data: None,
            })?;
        let mut subs = self.subscriptions.lock().unwrap_or_else(|p| p.into_inner());
        subs.insert(uri.to_string());
        Ok(serde_json::json!({}))
    }

    // ── prompts ─────────────────────────────────────────────────────

    fn handle_prompts_list(&self) -> serde_json::Value {
        serde_json::json!({"prompts": [
            {"name":"seed_diagnose","description":"Diagnose seed health: status, witness, thermal, store.","arguments":[]},
            {"name":"seed_safe_gpio_setup","description":"Guide for safely configuring GPIO pins.","arguments":[
                {"name":"pin","description":"GPIO pin number","required":true},
                {"name":"direction","description":"Pin direction: in or out","required":true}
            ]},
            {"name":"seed_run_kernel","description":"Run an RVF optimization kernel with safety checks.","arguments":[
                {"name":"kernelId","description":"Kernel ID (default: optimize)","required":false}
            ]},
        ]})
    }

    fn handle_prompts_get(
        &self,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JsonRpcError {
                code: ERR_INVALID_PARAMS,
                message: "Missing 'name' parameter".into(),
                data: None,
            })?;

        let get_arg = |key: &str| -> &str {
            params.get("arguments").and_then(|a| a.get(key)).and_then(|v| v.as_str()).unwrap_or("")
        };
        let msg = |text: String| serde_json::json!({"role":"user","content":{"type":"text","text":text}});
        let (desc, messages) = match name {
            "seed_diagnose" => ("Diagnose seed device health", vec![msg(
                "Diagnose this Cognitum seed: 1) status+uptime, 2) witness chain (verify=true), 3) store health, 4) thermal state. Report anomalies.".into()
            )]),
            "seed_safe_gpio_setup" => {
                let pin = if get_arg("pin").is_empty() { "unknown" } else { get_arg("pin") };
                let dir = if get_arg("direction").is_empty() { "in" } else { get_arg("direction") };
                ("Safely configure a GPIO pin", vec![msg(format!(
                    "Configure GPIO pin {} as '{}' on Pi Zero 2 W. Check allowlist, reserved pins, pullup/pulldown, current limits. Verify with seed.gpio.read.", pin, dir
                ))])
            }
            "seed_run_kernel" => {
                let kid = if get_arg("kernelId").is_empty() { "optimize" } else { get_arg("kernelId") };
                ("Run an RVF optimization kernel", vec![msg(format!(
                    "Run '{}' kernel: check status, verify paired+non-empty, invoke kernel.call, monitor task, interpret results.", kid
                ))])
            }
            _ => return Err(JsonRpcError { code: ERR_INVALID_PARAMS, message: format!("Unknown prompt: {name}"), data: None }),
        };
        Ok(serde_json::json!({"description": desc, "messages": messages}))
    }

    // ── tasks ───────────────────────────────────────────────────────

    fn handle_tasks_list(&self) -> serde_json::Value {
        let tasks = self.tasks.list_tasks();
        let items: Vec<serde_json::Value> = tasks
            .iter()
            .map(|(id, tool, status)| {
                serde_json::json!({
                    "id": id,
                    "tool": tool,
                    "status": status,
                })
            })
            .collect();
        serde_json::json!({ "tasks": items })
    }

    fn handle_tasks_get(
        &self,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let id = params
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JsonRpcError {
                code: ERR_INVALID_PARAMS,
                message: "Missing 'id' parameter".into(),
                data: None,
            })?;

        match self.tasks.get_task(id) {
            Some((status, result)) => Ok(serde_json::json!({
                "id": id,
                "status": status.as_str(),
                "result": result,
            })),
            None => Err(JsonRpcError {
                code: ERR_INVALID_PARAMS,
                message: format!("Task not found: {id}"),
                data: None,
            }),
        }
    }

    fn handle_tasks_cancel(
        &self,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let id = params
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JsonRpcError {
                code: ERR_INVALID_PARAMS,
                message: "Missing 'id' parameter".into(),
                data: None,
            })?;

        let cancelled = self.tasks.cancel_task(id);
        Ok(serde_json::json!({
            "id": id,
            "cancelled": cancelled,
        }))
    }

    // ── completion ──────────────────────────────────────────────────

    fn handle_completion(
        &self,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let ref_type = params
            .get("ref")
            .and_then(|v| v.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let partial = params
            .get("argument")
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let values: Vec<&str> = match ref_type {
            "ref/tool" => ALL_TOOLS
                .iter()
                .filter(|t| t.starts_with(partial))
                .copied()
                .collect(),
            "ref/resource" => {
                let prefixes = ["seed://", "rvf://", "witness://", "telemetry://"];
                prefixes
                    .iter()
                    .filter(|p| p.starts_with(partial))
                    .copied()
                    .collect()
            }
            "ref/prompt" => {
                let names = ["seed_diagnose", "seed_safe_gpio_setup", "seed_run_kernel"];
                names
                    .iter()
                    .filter(|n| n.starts_with(partial))
                    .copied()
                    .collect()
            }
            _ => Vec::new(),
        };

        Ok(serde_json::json!({
            "completion": {
                "values": values,
                "hasMore": false,
                "total": values.len(),
            }
        }))
    }
}

// ── Helper functions ────────────────────────────────────────────────

/// Require a u64 field from JSON arguments.
fn require_u64(args: &serde_json::Value, key: &str) -> Result<u64, JsonRpcError> {
    args.get(key).and_then(|v| v.as_u64()).ok_or_else(|| JsonRpcError {
        code: ERR_INVALID_PARAMS, message: format!("Missing '{key}' parameter"), data: None,
    })
}

/// Parse an f32 array from a JSON argument.
fn parse_f32_array(args: &serde_json::Value, key: &str) -> Result<Vec<f32>, JsonRpcError> {
    args.get(key).and_then(|v| v.as_array()).ok_or_else(|| JsonRpcError {
        code: ERR_INVALID_PARAMS, message: format!("Missing '{key}' array"), data: None,
    }).map(|arr| arr.iter().filter_map(|v| v.as_f64().map(|f| f as f32)).collect())
}

/// Build a tool schema entry for tools/list.
fn tool_schema(name: &str, desc: &str, schema: &serde_json::Value, is_task: bool) -> serde_json::Value {
    let mut e = serde_json::json!({"name": name, "description": desc, "inputSchema": schema});
    if is_task { e["annotations"] = serde_json::json!({"taskRequired": true}); }
    e
}

/// Wrap a JSON body in MCP tool content format (text + structured).
fn tool_content(body: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "content": [
            {
                "type": "text",
                "text": serde_json::to_string(body).unwrap_or_default(),
            },
        ],
    })
}

/// Hex-encode a byte slice without pulling in a `hex` crate.
fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

/// Read a GPIO pin via sysfs (Linux only). Returns 0 or 1.
#[cfg(target_os = "linux")]
fn read_gpio_sysfs(pin: u32) -> Result<u8, String> {
    let path = format!("/sys/class/gpio/gpio{pin}/value");
    match std::fs::read_to_string(&path) {
        Ok(s) => {
            let val = s.trim().parse::<u8>().unwrap_or(0);
            Ok(val)
        }
        Err(_) => Ok(0), // pin not exported or not readable
    }
}

#[cfg(not(target_os = "linux"))]
fn read_gpio_sysfs(_pin: u32) -> Result<u8, String> {
    Ok(0) // virtual mode
}

/// Write to a GPIO pin via sysfs (Linux only).
#[cfg(target_os = "linux")]
fn write_gpio_sysfs(pin: u32, value: u8) -> Result<(), String> {
    let path = format!("/sys/class/gpio/gpio{pin}/value");
    std::fs::write(&path, if value > 0 { "1" } else { "0" })
        .map_err(|e| format!("write gpio {pin}: {e}"))
}

#[cfg(not(target_os = "linux"))]
fn write_gpio_sysfs(_pin: u32, _value: u8) -> Result<(), String> {
    Ok(()) // virtual mode
}

// ── McpHandler trait impl (bridges mcp_transport types) ─────────────

impl crate::mcp_transport::McpHandler for McpServer {
    fn handle_request(
        &self,
        req: &crate::mcp_transport::JsonRpcRequest,
    ) -> Option<crate::mcp_transport::JsonRpcResponse> {
        // Convert transport request to mcp request
        let mcp_req = JsonRpcRequest {
            jsonrpc: req.jsonrpc.clone(),
            id: req.id.clone(),
            method: req.method.clone(),
            params: req.params.clone(),
        };

        // Dispatch through the MCP server logic
        let mcp_resp = self.handle_request(&mcp_req)?;

        // Convert mcp response to transport response
        Some(crate::mcp_transport::JsonRpcResponse {
            jsonrpc: "2.0",
            id: mcp_resp.id.unwrap_or(serde_json::Value::Null),
            result: mcp_resp.result,
            error: mcp_resp.error.map(|e| crate::mcp_transport::JsonRpcError {
                code: e.code as i64,
                message: e.message,
                data: e.data,
            }),
        })
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicU32;

    /// Create a minimal McpServer backed by an in-memory RVF store for testing.
    fn test_server() -> McpServer {
        let dir = std::env::temp_dir().join(format!("mcp-test-{}", rand::random::<u32>()));
        let _ = std::fs::create_dir_all(&dir);
        let shared = crate::rvf_bridge::SharedStore::new(
            crate::rvf_bridge::RvfStateStore::open_or_create(&dir, 8).unwrap(),
        );
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let state = Arc::new(DeviceState {
            store: shared, device_id: "test-device-0001".into(), device_key_pub: "test-pubkey".into(),
            start_time: std::time::Instant::now(), paired: AtomicBool::new(false),
            pair_window_until: AtomicU64::new(0), last_optimize: AtomicU64::new(0),
            optimize_count: AtomicU64::new(0), boundary_report: Mutex::new(None),
            boundary_recompute: AtomicBool::new(false), changes_since_boundary: AtomicU32::new(0),
            sensor_state: None, temporal_state: None, overclock_state: None,
            #[cfg(feature = "cognitive-container")] cognitive_state: None,
            data_dir: dir, rate_limiter: crate::rate_limit::RateLimiter::new(), mtls_active: false,
            boot_measurements: Mutex::new(None), discovery_state: crate::discovery::DiscoveryState::new(),
            delta_sync_state: crate::delta_sync::DeltaSyncState::new("test-device-0001".into()),
            signing_key: Arc::new(ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()),
            build_key: None,
            clients: std::sync::RwLock::new(Vec::new()),
        });
        McpServer::new(state)
    }

    fn make_req(method: &str, id: Option<serde_json::Value>, params: serde_json::Value) -> JsonRpcRequest {
        JsonRpcRequest { jsonrpc: "2.0".into(), id, method: method.into(), params }
    }

    #[test]
    fn test_jsonrpc_parse_valid() {
        let req: JsonRpcRequest = serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#).unwrap();
        assert_eq!(req.method, "initialize");
        assert_eq!(req.id, Some(json!(1)));
    }
    #[test]
    fn test_jsonrpc_parse_invalid() {
        assert!(serde_json::from_str::<JsonRpcRequest>(r#"{"not json rpc"#).is_err());
    }
    #[test]
    fn test_policy_default_deny() {
        let p = McpPolicy::default_local();
        assert!(p.is_tool_allowed("seed.status.get"));
        assert!(p.is_tool_allowed("seed.memory.query"));
        assert!(!p.is_tool_allowed("seed.rvf.kernel.call"));
        assert!(!p.is_tool_allowed("seed.gpio.write"));
        assert!(!p.is_tool_allowed("seed.gpio.read"));
        assert!(!p.is_tool_allowed("seed.swarm.status"));
    }
    #[test]
    fn test_policy_grant_group() {
        let mut p = McpPolicy::default_local();
        assert!(!p.is_tool_allowed("seed.swarm.status"));
        p.grant_group(ToolGroup::Swarm);
        assert!(p.is_tool_allowed("seed.swarm.status"));
        assert!(p.is_tool_allowed("seed.swarm.peers.list"));
    }
    #[test]
    fn test_policy_revoke_group() {
        let mut p = McpPolicy::default_local();
        assert!(p.is_tool_allowed("seed.memory.query"));
        p.revoke_group(ToolGroup::Memory);
        assert!(!p.is_tool_allowed("seed.memory.query"));
        assert!(!p.is_tool_allowed("seed.memory.upsert"));
    }
    #[test]
    fn test_policy_all_group() {
        let mut p = McpPolicy::default_local();
        p.grant_group(ToolGroup::All);
        for t in ALL_TOOLS { assert!(p.is_tool_allowed(t), "Tool {} denied with All", t); }
    }
    #[test]
    fn test_policy_hash_deterministic() {
        let (p1, p2) = (McpPolicy::default_local(), McpPolicy::default_local());
        assert_eq!(p1.policy_hash(), p2.policy_hash());
        assert_eq!(p1.policy_hash().len(), 64);
    }
    #[test]
    fn test_task_lifecycle() {
        let tm = TaskManager::new();
        let id = tm.create_task("seed.memory.upsert");
        assert!(id.starts_with("task-"));
        let (s, r) = tm.get_task(&id).unwrap();
        assert_eq!(s.as_str(), "running"); assert!(r.is_none());
        tm.complete_task(&id, json!({"vectorId": 42}));
        let (s, r) = tm.get_task(&id).unwrap();
        assert_eq!(s.as_str(), "completed"); assert!(r.is_some());
        assert_eq!(tm.list_tasks().len(), 1);
    }
    #[test]
    fn test_task_cancel() {
        let tm = TaskManager::new();
        let id = tm.create_task("seed.rvf.kernel.call");
        assert!(tm.cancel_task(&id));
        assert_eq!(tm.get_task(&id).unwrap().0.as_str(), "cancelled");
        assert!(!tm.cancel_task(&id));
    }
    #[test]
    fn test_task_fail() {
        let tm = TaskManager::new();
        let id = tm.create_task("test");
        tm.fail_task(&id, "broke".into());
        assert_eq!(tm.get_task(&id).unwrap().0.as_str(), "failed");
    }
    #[test]
    fn test_initialize_lifecycle() {
        let srv = test_server();
        // Before init: fail
        let resp = srv.handle_request(&make_req("tools/list", Some(json!(1)), json!({}))).unwrap();
        assert_eq!(resp.error.as_ref().unwrap().code, ERR_NOT_INITIALIZED);
        // Init
        let resp = srv.handle_request(&make_req("initialize", Some(json!(2)), json!({"protocolVersion":"2025-11-25"}))).unwrap();
        let r = resp.result.unwrap();
        assert_eq!(r["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(r["serverInfo"]["name"], MCP_SERVER_NAME);
        // Notification (no response)
        assert!(srv.handle_request(&make_req("notifications/initialized", None, json!({}))).is_none());
        // Now tools/list works
        assert!(srv.handle_request(&make_req("tools/list", Some(json!(3)), json!({}))).unwrap().result.is_some());
    }
    #[test]
    fn test_tool_denied_before_init() {
        let srv = test_server();
        let resp = srv.handle_request(&make_req("tools/call", Some(json!(1)), json!({"name":"seed.status.get","arguments":{}}))).unwrap();
        assert_eq!(resp.error.as_ref().unwrap().code, ERR_NOT_INITIALIZED);
    }
    /// Helper: parse tool content text from tool result.
    fn parse_tool_body(result: &serde_json::Value) -> serde_json::Value {
        let text = result["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }
    /// Helper: create an initialized test server.
    fn init_server() -> McpServer {
        let srv = test_server();
        srv.initialized.store(true, Ordering::Release);
        srv
    }
    #[test]
    fn test_status_get_response() {
        let srv = init_server();
        let body = parse_tool_body(&srv.tool_status_get().unwrap());
        assert_eq!(body["deviceId"], "test-device-0001");
        assert!(body["epoch"].is_number());
        assert_eq!(body["paired"], false);
    }
    #[test]
    fn test_policy_get_response() {
        let srv = init_server();
        let body = parse_tool_body(&srv.tool_policy_get().unwrap());
        assert!(body["policy"]["allowedGroups"].is_array());
        assert!(body["policy"]["policyHash"].is_string());
        assert!(body["witnessHead"].is_string());
    }
    #[test]
    fn test_tools_list_returns_12() {
        let srv = init_server();
        let tools = srv.handle_tools_list()["tools"].as_array().unwrap().clone();
        assert_eq!(tools.len(), 12);
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for t in ALL_TOOLS { assert!(names.contains(t), "Missing: {t}"); }
    }
    #[test]
    fn test_resources_list() {
        let srv = init_server();
        let res = srv.handle_resources_list()["resources"].as_array().unwrap().clone();
        assert_eq!(res.len(), 4);
        let uris: Vec<&str> = res.iter().filter_map(|r| r["uri"].as_str()).collect();
        for scheme in &["seed://", "rvf://", "witness://", "telemetry://"] {
            assert!(uris.iter().any(|u| u.starts_with(scheme)), "Missing {scheme}");
        }
    }
    #[test]
    fn test_prompts_list() {
        let srv = init_server();
        let prompts = srv.handle_prompts_list()["prompts"].as_array().unwrap().clone();
        assert_eq!(prompts.len(), 3);
        let names: Vec<&str> = prompts.iter().filter_map(|p| p["name"].as_str()).collect();
        for n in &["seed_diagnose", "seed_safe_gpio_setup", "seed_run_kernel"] {
            assert!(names.contains(n));
        }
    }
    #[test]
    fn test_completion_complete() {
        let srv = init_server();
        let r = srv.handle_completion(&json!({"ref":{"type":"ref/tool"},"argument":{"value":"seed.memory"}})).unwrap();
        let vals = r["completion"]["values"].as_array().unwrap();
        assert_eq!(vals.len(), 2);
        assert!(vals.contains(&json!("seed.memory.query")));
        let r = srv.handle_completion(&json!({"ref":{"type":"ref/prompt"},"argument":{"value":"seed_"}})).unwrap();
        assert_eq!(r["completion"]["values"].as_array().unwrap().len(), 3);
    }
    #[test]
    fn test_kernel_call_denied_default() {
        let srv = init_server();
        let err = srv.handle_tools_call(&json!({"name":"seed.rvf.kernel.call","arguments":{}})).unwrap_err();
        assert_eq!(err.code, ERR_POLICY_DENIED);
        assert!(err.data.is_some());
    }
    #[test]
    fn test_gpio_write_denied_default() {
        let srv = init_server();
        assert_eq!(srv.handle_tools_call(&json!({"name":"seed.gpio.write","arguments":{"pin":17,"value":1}})).unwrap_err().code, ERR_POLICY_DENIED);
    }
    #[test]
    fn test_memory_query_allowed_default() {
        let srv = init_server();
        let val = srv.handle_tools_call(&json!({"name":"seed.memory.query","arguments":{"query":[1.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0],"k":5}})).unwrap();
        assert_eq!(parse_tool_body(&val)["count"], 0);
    }
    #[test]
    fn test_memory_upsert_and_query() {
        let srv = init_server();
        let val = srv.handle_tools_call(&json!({"name":"seed.memory.upsert","arguments":{"embedding":[1.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0],"metadata":{"label":"test"}}})).unwrap();
        assert!(val.get("taskId").is_some());
        let val = srv.handle_tools_call(&json!({"name":"seed.memory.query","arguments":{"query":[1.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0],"k":1}})).unwrap();
        assert_eq!(parse_tool_body(&val)["count"], 1);
    }
    #[test]
    fn test_witness_get_response() {
        let srv = init_server();
        let body = parse_tool_body(&srv.tool_witness_get(&json!({})).unwrap());
        assert!(body["headHash"].is_string());
        assert!(body["depth"].is_number());
    }
    #[test]
    fn test_resources_read_status() {
        let srv = init_server();
        let val = srv.handle_resources_read(&json!({"uri":"seed://test-device-0001/status"})).unwrap();
        assert!(val["contents"][0]["text"].is_string());
    }
    #[test]
    fn test_resources_read_unknown() {
        let srv = init_server();
        assert!(srv.handle_resources_read(&json!({"uri":"unknown://foo/bar"})).is_err());
    }
    #[test]
    fn test_invalid_jsonrpc_version() {
        let srv = test_server();
        let req = JsonRpcRequest { jsonrpc: "1.0".into(), id: Some(json!(1)), method: "initialize".into(), params: json!({}) };
        assert_eq!(srv.handle_request(&req).unwrap().error.unwrap().code, ERR_INVALID_REQUEST);
    }
    #[test]
    fn test_unknown_method() {
        let srv = init_server();
        let resp = srv.handle_request(&make_req("nonexistent/method", Some(json!(1)), json!({}))).unwrap();
        assert_eq!(resp.error.unwrap().code, ERR_METHOD_NOT_FOUND);
    }
    #[test]
    fn test_logging_set_level() {
        let srv = init_server();
        srv.handle_request(&make_req("logging/setLevel", Some(json!(1)), json!({"level":"debug"}))).unwrap();
        assert_eq!(*srv.log_level.lock().unwrap(), "debug");
    }
    #[test]
    fn test_swarm_status_denied_then_granted() {
        let srv = init_server();
        assert!(srv.handle_tools_call(&json!({"name":"seed.swarm.status","arguments":{}})).is_err());
        srv.policy.lock().unwrap().grant_group(ToolGroup::Swarm);
        assert!(srv.handle_tools_call(&json!({"name":"seed.swarm.status","arguments":{}})).is_ok());
    }
    #[test]
    fn test_rvf_container_list_granted() {
        let srv = init_server();
        srv.policy.lock().unwrap().grant_group(ToolGroup::Rvf);
        let val = srv.handle_tools_call(&json!({"name":"seed.rvf.container.list","arguments":{}})).unwrap();
        assert_eq!(parse_tool_body(&val)["count"], 1);
    }
    #[test]
    fn test_gpio_pin_allowlist() {
        let srv = init_server();
        srv.policy.lock().unwrap().grant_group(ToolGroup::Gpio);
        assert_eq!(srv.dispatch_tool("seed.gpio.read", &json!({"pin":17})).unwrap_err().code, ERR_POLICY_DENIED);
        srv.policy.lock().unwrap().gpio_pins.push(17);
        assert!(srv.dispatch_tool("seed.gpio.read", &json!({"pin":17})).is_ok());
    }
}
