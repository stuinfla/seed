//! MCP tool, resource, and prompt schema definitions for the Cognitum Seed proxy.
//!
//! Defines JSON schemas for all 12 MCP tools, 5 static resources, 4 resource
//! templates, and 3 guided prompts.  No runtime logic — just types and metadata
//! consumed by `mcp_proxy.rs` when responding to `tools/list`, `resources/list`,
//! `resources/templates/list`, and `prompts/list`.

use serde::{Deserialize, Serialize};

// ── Tool definitions ────────────────────────────────────────────────

/// MCP tool definition returned by `tools/list`.
#[derive(Debug, Serialize)]
pub struct ToolDefinition {
    /// Dotted tool name (e.g. `seed.status.get`).
    pub name: String,
    /// Human-readable description shown to the LLM.
    pub description: String,
    /// JSON Schema describing the tool's input parameters.
    #[serde(rename = "inputSchema")]
    pub input_schema: serde_json::Value,
    /// Optional execution hints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<ToolExecution>,
}

/// Execution metadata for a tool.
#[derive(Debug, Serialize)]
pub struct ToolExecution {
    /// Whether this tool requires task-based (async) execution.
    #[serde(rename = "taskSupport")]
    pub task_support: TaskSupport,
}

/// Task-based execution support level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskSupport {
    /// Tool MUST run as a task (write operations, kernel calls).
    Required,
    /// Tool MAY run as a task but can also return inline.
    Optional,
    /// Tool always returns inline.
    #[serde(rename = "none")]
    None,
}

// ── Resource definitions ────────────────────────────────────────────

/// MCP resource definition for `resources/list`.
#[derive(Debug, Serialize)]
pub struct ResourceDefinition {
    /// Stable URI for this resource (e.g. `seed://status`).
    pub uri: String,
    /// Human-readable name.
    pub name: String,
    /// Optional longer description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// MIME type of the resource content.
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// MCP resource template for `resources/templates/list`.
#[derive(Debug, Serialize)]
pub struct ResourceTemplate {
    /// URI template with `{param}` placeholders.
    #[serde(rename = "uriTemplate")]
    pub uri_template: String,
    /// Human-readable name.
    pub name: String,
    /// Optional longer description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// MIME type of the resource content.
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

// ── Prompt definitions ──────────────────────────────────────────────

/// MCP prompt definition for `prompts/list`.
#[derive(Debug, Serialize)]
pub struct PromptDefinition {
    /// Prompt name (e.g. `seed_diagnose`).
    pub name: String,
    /// Human-readable description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Prompt arguments (template variables).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Vec<PromptArgument>>,
}

/// A single argument accepted by a prompt template.
#[derive(Debug, Serialize)]
pub struct PromptArgument {
    /// Argument name used in the template.
    pub name: String,
    /// Human-readable description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether this argument must be supplied.
    pub required: bool,
}

// ── Tool catalogue ──────────────────────────────────────────────────

/// Return definitions for all 12 MCP tools.
///
/// Tools are grouped by domain:
/// - **Observation** (2): status, policy
/// - **Memory** (2): query, upsert
/// - **RVF/Kernel** (3): container.list, kernel.list, kernel.call
/// - **Witness** (1): witness.get
/// - **GPIO** (2): gpio.read, gpio.write
/// - **Swarm** (2): swarm.status, swarm.peers.list
pub fn all_tools() -> Vec<ToolDefinition> {
    vec![
        // ── A. Observation Tools ────────────────────────────────────
        tool_status_get(),
        tool_policy_get(),
        // ── B. Memory Tools ─────────────────────────────────────────
        tool_memory_query(),
        tool_memory_upsert(),
        // ── C. RVF / Kernel Tools ───────────────────────────────────
        tool_rvf_container_list(),
        tool_rvf_kernel_list(),
        tool_rvf_kernel_call(),
        // ── D. Witness Tools ────────────────────────────────────────
        tool_witness_get(),
        // ── E. GPIO Tools ───────────────────────────────────────────
        tool_gpio_read(),
        tool_gpio_write(),
        // ── F. Swarm Tools ──────────────────────────────────────────
        tool_swarm_status(),
        tool_swarm_peers_list(),
    ]
}

// ── Observation tools ───────────────────────────────────────────────

fn tool_status_get() -> ToolDefinition {
    ToolDefinition {
        name: "seed.status.get".into(),
        description: "Get Seed device status including hardware info, firmware version, \
                       and store statistics"
            .into(),
        input_schema: empty_object_schema(),
        execution: Some(ToolExecution { task_support: TaskSupport::None }),
    }
}

fn tool_policy_get() -> ToolDefinition {
    ToolDefinition {
        name: "seed.policy.get".into(),
        description: "Get current MCP policy including allowed tools, scopes, and budgets".into(),
        input_schema: empty_object_schema(),
        execution: Some(ToolExecution { task_support: TaskSupport::None }),
    }
}

// ── Memory tools ────────────────────────────────────────────────────

fn tool_memory_query() -> ToolDefinition {
    ToolDefinition {
        name: "seed.memory.query".into(),
        description: "Query the vector memory store with semantic search, optional filters, \
                       and witness tracking"
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Natural language or vector query string"
                },
                "k": {
                    "type": "integer",
                    "default": 10,
                    "description": "Number of results to return"
                },
                "collection": {
                    "type": "string",
                    "description": "Restrict to a named collection"
                },
                "filters": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "field_id": { "type": "integer" },
                            "op": {
                                "type": "string",
                                "enum": ["eq", "neq", "gt", "lt", "gte", "lte", "contains"]
                            },
                            "value": {}
                        },
                        "required": ["field_id", "op", "value"]
                    },
                    "description": "Metadata filter predicates"
                },
                "includeSnippets": {
                    "type": "boolean",
                    "default": true
                },
                "includeWitness": {
                    "type": "boolean",
                    "default": true
                }
            },
            "required": ["query"]
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::Optional }),
    }
}

fn tool_memory_upsert() -> ToolDefinition {
    ToolDefinition {
        name: "seed.memory.upsert".into(),
        description: "Insert or update a document/vector in the memory store \
                       (disabled by default \u{2014} requires explicit policy grant)"
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "collection": {
                    "type": "string"
                },
                "id": {
                    "type": "string",
                    "description": "Vector/document ID (auto-generated if omitted)"
                },
                "documentText": {
                    "type": "string",
                    "description": "Text to embed"
                },
                "embedding": {
                    "type": "array",
                    "items": { "type": "number" },
                    "description": "Pre-computed embedding vector"
                },
                "metadata": {
                    "type": "object",
                    "description": "Key-value metadata"
                },
                "writeMode": {
                    "type": "string",
                    "enum": ["create", "update", "upsert"],
                    "default": "upsert"
                }
            },
            "required": ["collection"]
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::Required }),
    }
}

// ── RVF / Kernel tools ──────────────────────────────────────────────

fn tool_rvf_container_list() -> ToolDefinition {
    ToolDefinition {
        name: "seed.rvf.container.list".into(),
        description: "List mounted RVF containers with size, content hash, and mount status".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "cursor": { "type": "string" }
            }
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::None }),
    }
}

fn tool_rvf_kernel_list() -> ToolDefinition {
    ToolDefinition {
        name: "seed.rvf.kernel.list".into(),
        description: "List available kernels, optionally filtered by container".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "containerId": { "type": "string" }
            }
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::None }),
    }
}

fn tool_rvf_kernel_call() -> ToolDefinition {
    ToolDefinition {
        name: "seed.rvf.kernel.call".into(),
        description: "Execute an RVF kernel with explicit budgets. Returns a task ID for \
                       async tracking. Requires explicit scope grant."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "kernelId": {
                    "type": "string"
                },
                "args": {
                    "type": "object"
                },
                "budget": {
                    "type": "object",
                    "properties": {
                        "cpuMs": {
                            "type": "integer",
                            "description": "CPU time budget in milliseconds"
                        },
                        "memBytes": {
                            "type": "integer",
                            "description": "Memory budget in bytes"
                        }
                    },
                    "required": ["cpuMs", "memBytes"]
                },
                "inputResources": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "URIs of input resources"
                },
                "outputAsResources": {
                    "type": "boolean",
                    "default": true
                }
            },
            "required": ["kernelId", "args", "budget"]
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::Required }),
    }
}

// ── Witness tools ───────────────────────────────────────────────────

fn tool_witness_get() -> ToolDefinition {
    ToolDefinition {
        name: "seed.witness.get".into(),
        description: "Retrieve and verify a witness chain entry by ID".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "witnessId": { "type": "string" }
            },
            "required": ["witnessId"]
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::None }),
    }
}

// ── GPIO tools ──────────────────────────────────────────────────────

fn tool_gpio_read() -> ToolDefinition {
    ToolDefinition {
        name: "seed.gpio.read".into(),
        description: "Read a GPIO pin value. Pin must be in the policy allowlist.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "pin": {
                    "type": "integer",
                    "description": "GPIO pin number (must be in allowlist)"
                },
                "mode": {
                    "type": "string",
                    "enum": ["digital", "analog"]
                },
                "sampleMs": {
                    "type": "integer",
                    "description": "Sampling duration in ms"
                }
            },
            "required": ["pin", "mode"]
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::Optional }),
    }
}

fn tool_gpio_write() -> ToolDefinition {
    ToolDefinition {
        name: "seed.gpio.write".into(),
        description: "Write to a GPIO pin. Requires pairing and policy grant. \
                       Pin must be in allowlist."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "pin": {
                    "type": "integer"
                },
                "mode": {
                    "type": "string",
                    "enum": ["digital", "pwm"]
                },
                "value": {
                    "type": "number"
                },
                "pwmHz": {
                    "type": "integer",
                    "description": "PWM frequency (required for pwm mode)"
                }
            },
            "required": ["pin", "mode", "value"]
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::Required }),
    }
}

// ── Swarm tools ─────────────────────────────────────────────────────

fn tool_swarm_status() -> ToolDefinition {
    ToolDefinition {
        name: "seed.swarm.status".into(),
        description: "Get swarm mode status including peer count and shard assignment".into(),
        input_schema: empty_object_schema(),
        execution: Some(ToolExecution { task_support: TaskSupport::None }),
    }
}

fn tool_swarm_peers_list() -> ToolDefinition {
    ToolDefinition {
        name: "seed.swarm.peers.list".into(),
        description: "List connected swarm peers with capabilities and last-seen timestamps"
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "cursor": { "type": "string" }
            }
        }),
        execution: Some(ToolExecution { task_support: TaskSupport::None }),
    }
}

// ── Schema helpers ──────────────────────────────────────────────────

/// Return a JSON Schema for an empty object (no required properties).
fn empty_object_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {}
    })
}

// ── Resource catalogue ──────────────────────────────────────────────

/// Return definitions for all 5 static MCP resources.
pub fn all_resources() -> Vec<ResourceDefinition> {
    vec![
        ResourceDefinition {
            uri: "seed://status".into(),
            name: "Device Status".into(),
            description: Some("Current device status and health".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceDefinition {
            uri: "seed://policy".into(),
            name: "MCP Policy".into(),
            description: Some("Active MCP access control policy".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceDefinition {
            uri: "rvf://store/status".into(),
            name: "Vector Store Status".into(),
            description: Some("Vector store statistics and health".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceDefinition {
            uri: "witness://head".into(),
            name: "Witness Chain Head".into(),
            description: Some("Latest witness chain entry".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceDefinition {
            uri: "telemetry://thermal".into(),
            name: "Thermal Telemetry".into(),
            description: Some("SoC temperature time series".into()),
            mime_type: Some("application/json".into()),
        },
    ]
}

/// Return definitions for all 4 resource templates (parameterized URIs).
pub fn all_resource_templates() -> Vec<ResourceTemplate> {
    vec![
        ResourceTemplate {
            uri_template: "rvf://containers/{containerId}".into(),
            name: "RVF Container".into(),
            description: Some("Container details".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceTemplate {
            uri_template: "rvf://containers/{containerId}/kernels/{kernelId}".into(),
            name: "RVF Kernel".into(),
            description: Some("Kernel definition".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceTemplate {
            uri_template: "witness://{witnessId}".into(),
            name: "Witness Entry".into(),
            description: Some("Specific witness chain entry".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceTemplate {
            uri_template: "gpio://pin/{pin}".into(),
            name: "GPIO Pin".into(),
            description: Some("GPIO pin state".into()),
            mime_type: Some("text/plain".into()),
        },
    ]
}

// ── Prompt catalogue ────────────────────────────────────────────────

/// Return definitions for all 3 guided prompts.
pub fn all_prompts() -> Vec<PromptDefinition> {
    vec![
        PromptDefinition {
            name: "seed_diagnose".into(),
            description: Some(
                "Guided device health diagnosis using status, policy, and kernel tools".into(),
            ),
            arguments: None,
        },
        PromptDefinition {
            name: "seed_safe_gpio_setup".into(),
            description: Some(
                "Safe GPIO pin setup with policy check and user confirmation".into(),
            ),
            arguments: Some(vec![
                PromptArgument {
                    name: "pin".into(),
                    description: Some("GPIO pin number to configure".into()),
                    required: true,
                },
                PromptArgument {
                    name: "intendedUse".into(),
                    description: Some("What the pin will be used for".into()),
                    required: true,
                },
            ]),
        },
        PromptDefinition {
            name: "seed_run_kernel".into(),
            description: Some(
                "Execute an RVF kernel, wait for completion, and verify the witness chain".into(),
            ),
            arguments: Some(vec![
                PromptArgument {
                    name: "kernelId".into(),
                    description: Some("ID of the kernel to run".into()),
                    required: true,
                },
                PromptArgument {
                    name: "goal".into(),
                    description: Some("High-level goal for the kernel invocation".into()),
                    required: true,
                },
            ]),
        },
    ]
}

/// Expand a prompt template into its message list.
///
/// Returns `Err` if the prompt name is unknown or a required argument is missing.
pub fn get_prompt_messages(
    name: &str,
    args: &serde_json::Value,
) -> Result<Vec<serde_json::Value>, String> {
    match name {
        "seed_diagnose" => Ok(vec![serde_json::json!({
            "role": "user",
            "content": {
                "type": "text",
                "text": "Please diagnose the health of this Cognitum Seed device. \
                         Start by calling seed.status.get, then seed.policy.get, then \
                         seed.rvf.kernel.list. Summarize the device health, flag any \
                         anomalies, and recommend actions if needed."
            }
        })]),

        "seed_safe_gpio_setup" => {
            let pin = args
                .get("pin")
                .and_then(|v| v.as_str().or_else(|| v.as_u64().map(|_| "")))
                .ok_or_else(|| "missing required argument: pin".to_string())?;
            // Support both string and integer pin values.
            let pin_str = if pin.is_empty() {
                // Was parsed as u64 above — extract the raw value.
                args.get("pin")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
                    .unwrap_or_default()
            } else {
                pin.to_string()
            };
            let intended_use = args
                .get("intendedUse")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required argument: intendedUse".to_string())?;

            let text = format!(
                "I want to set up GPIO pin {pin} for {use_}. Before proceeding:\n\
                 1. Call seed.policy.get to verify pin {pin} is in the GPIO allowlist\n\
                 2. Confirm with me that this is the correct pin and intended use\n\
                 3. Only then call seed.gpio.write\n\n\
                 Do NOT proceed without my explicit confirmation.",
                pin = pin_str,
                use_ = intended_use,
            );
            Ok(vec![serde_json::json!({
                "role": "user",
                "content": { "type": "text", "text": text }
            })])
        }

        "seed_run_kernel" => {
            let kernel_id = args
                .get("kernelId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required argument: kernelId".to_string())?;
            let goal = args
                .get("goal")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required argument: goal".to_string())?;

            let text = format!(
                "Run the kernel '{kernel_id}' to achieve this goal: {goal}\n\n\
                 1. Call seed.rvf.kernel.call with appropriate budgets\n\
                 2. Wait for the task to complete\n\
                 3. Retrieve the witness entry with seed.witness.get\n\
                 4. Verify the witness chain shows valid inputs, outputs, and policy binding",
            );
            Ok(vec![serde_json::json!({
                "role": "user",
                "content": { "type": "text", "text": text }
            })])
        }

        _ => Err(format!("unknown prompt: {name}")),
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_all_tools_count() {
        assert_eq!(all_tools().len(), 12);
    }

    #[test]
    fn test_tool_names_unique() {
        let tools = all_tools();
        let names: HashSet<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names.len(), tools.len(), "duplicate tool name detected");
    }

    #[test]
    fn test_tool_names_prefixed() {
        for tool in all_tools() {
            assert!(
                tool.name.starts_with("seed."),
                "tool name '{}' must start with 'seed.'",
                tool.name,
            );
        }
    }

    #[test]
    fn test_task_support_required() {
        let tools = all_tools();
        let required_names = ["seed.rvf.kernel.call", "seed.gpio.write", "seed.memory.upsert"];
        for name in &required_names {
            let tool = tools.iter().find(|t| t.name == *name).unwrap();
            let support = tool.execution.as_ref().unwrap().task_support;
            assert_eq!(
                support,
                TaskSupport::Required,
                "tool '{}' should have TaskSupport::Required",
                name,
            );
        }
    }

    #[test]
    fn test_task_support_none() {
        let tools = all_tools();
        let none_names = ["seed.status.get", "seed.policy.get"];
        for name in &none_names {
            let tool = tools.iter().find(|t| t.name == *name).unwrap();
            let support = tool.execution.as_ref().unwrap().task_support;
            assert_eq!(
                support,
                TaskSupport::None,
                "tool '{}' should have TaskSupport::None",
                name,
            );
        }
    }

    #[test]
    fn test_all_resources_count() {
        assert_eq!(all_resources().len(), 5);
    }

    #[test]
    fn test_all_prompts_count() {
        assert_eq!(all_prompts().len(), 3);
    }

    #[test]
    fn test_prompt_diagnose_messages() {
        let msgs = get_prompt_messages("seed_diagnose", &serde_json::json!({})).unwrap();
        assert_eq!(msgs.len(), 1);
        let text = msgs[0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("seed.status.get"), "diagnose prompt should mention seed.status.get");
        assert!(
            text.contains("seed.policy.get"),
            "diagnose prompt should mention seed.policy.get",
        );
        assert!(
            text.contains("seed.rvf.kernel.list"),
            "diagnose prompt should mention seed.rvf.kernel.list",
        );
    }

    #[test]
    fn test_prompt_gpio_setup_messages() {
        let args = serde_json::json!({ "pin": "17", "intendedUse": "LED output" });
        let msgs = get_prompt_messages("seed_safe_gpio_setup", &args).unwrap();
        assert_eq!(msgs.len(), 1);
        let text = msgs[0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("pin 17"), "gpio prompt should interpolate pin number");
        assert!(text.contains("LED output"), "gpio prompt should interpolate intended use");
        assert!(
            text.contains("seed.policy.get"),
            "gpio prompt should reference policy check",
        );
    }

    #[test]
    fn test_prompt_gpio_setup_integer_pin() {
        let args = serde_json::json!({ "pin": 4, "intendedUse": "sensor input" });
        let msgs = get_prompt_messages("seed_safe_gpio_setup", &args).unwrap();
        let text = msgs[0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("pin 4"), "gpio prompt should handle integer pin");
    }

    #[test]
    fn test_prompt_gpio_setup_missing_arg() {
        let args = serde_json::json!({ "pin": "17" });
        let err = get_prompt_messages("seed_safe_gpio_setup", &args).unwrap_err();
        assert!(err.contains("intendedUse"), "should report missing intendedUse");
    }

    #[test]
    fn test_prompt_unknown() {
        let err = get_prompt_messages("nonexistent", &serde_json::json!({})).unwrap_err();
        assert!(err.contains("unknown prompt"));
    }

    #[test]
    fn test_input_schema_valid_json() {
        for tool in all_tools() {
            let schema = &tool.input_schema;
            assert_eq!(
                schema.get("type").and_then(|v| v.as_str()),
                Some("object"),
                "tool '{}' input schema must have type=object",
                tool.name,
            );
            assert!(
                schema.get("properties").is_some(),
                "tool '{}' input schema must have 'properties' key",
                tool.name,
            );
        }
    }

    #[test]
    fn test_resource_templates_count() {
        assert_eq!(all_resource_templates().len(), 4);
    }

    #[test]
    fn test_resource_uris_unique() {
        let resources = all_resources();
        let uris: HashSet<&str> = resources.iter().map(|r| r.uri.as_str()).collect();
        assert_eq!(uris.len(), resources.len(), "duplicate resource URI detected");
    }

    #[test]
    fn test_resource_template_uris_unique() {
        let templates = all_resource_templates();
        let uris: HashSet<&str> = templates.iter().map(|t| t.uri_template.as_str()).collect();
        assert_eq!(uris.len(), templates.len(), "duplicate template URI detected");
    }

    #[test]
    fn test_tool_serialization_roundtrip() {
        // Verify all tools serialize to valid JSON without panicking.
        let tools = all_tools();
        let json = serde_json::to_string(&tools).expect("tools should serialize");
        let parsed: serde_json::Value =
            serde_json::from_str(&json).expect("serialized tools should be valid JSON");
        assert!(parsed.is_array());
        assert_eq!(parsed.as_array().unwrap().len(), 12);
    }

    #[test]
    fn test_prompt_run_kernel_messages() {
        let args = serde_json::json!({ "kernelId": "optimize-v2", "goal": "compress vectors" });
        let msgs = get_prompt_messages("seed_run_kernel", &args).unwrap();
        assert_eq!(msgs.len(), 1);
        let text = msgs[0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("optimize-v2"), "kernel prompt should interpolate kernelId");
        assert!(text.contains("compress vectors"), "kernel prompt should interpolate goal");
        assert!(
            text.contains("seed.witness.get"),
            "kernel prompt should reference witness verification",
        );
    }

    #[test]
    fn test_prompt_run_kernel_missing_args() {
        let args = serde_json::json!({ "kernelId": "k1" });
        let err = get_prompt_messages("seed_run_kernel", &args).unwrap_err();
        assert!(err.contains("goal"), "should report missing goal argument");
    }

    #[test]
    fn test_task_support_optional() {
        let tools = all_tools();
        let optional_names = ["seed.memory.query", "seed.gpio.read"];
        for name in &optional_names {
            let tool = tools.iter().find(|t| t.name == *name).unwrap();
            let support = tool.execution.as_ref().unwrap().task_support;
            assert_eq!(
                support,
                TaskSupport::Optional,
                "tool '{}' should have TaskSupport::Optional",
                name,
            );
        }
    }
}
