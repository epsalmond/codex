use crate::agent::child_config::MAX_SPAWN_AGENT_MODEL_OVERRIDES;
use crate::agent::child_config::model_supports_multi_agent_backend;
use crate::session::multi_agents::ChildReportMode;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::protocol::MultiAgentVersion;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

pub const MULTI_AGENT_V1_NAMESPACE: &str = "multi_agent_v1";
const MULTI_AGENT_V1_NAMESPACE_DESCRIPTION: &str = "Tools for spawning and managing sub-agents.";

const SPAWN_AGENT_INHERITED_MODEL_GUIDANCE: &str = "Spawned agents inherit your current model by default. Omit `model` to use that preferred default; set `model` only when an explicit override is needed.";
const SPAWN_AGENT_INHERITED_MODEL_GUIDANCE_V2: &str = "Spawned agents inherit your current model by default. Do not set the `model` field unless the user explicitly asks for a different model.";
const SPAWN_AGENT_MODEL_CATALOG_GUIDANCE: &str =
    "Pick model overrides from the latest <model_catalog> listing.";
const SPAWN_AGENT_TYPE_OVERRIDE_DESCRIPTION_V1: &str = "Agent type override for the new agent. Omit to inherit the parent agent type with a full-history fork; otherwise, `default` is used.";
const SPAWN_AGENT_MODEL_OVERRIDE_DESCRIPTION: &str =
    "Model override for the new agent. Omit unless an explicit override is needed.";
const MAX_REASONING_EFFORT_CHARS_IN_SPAWN_AGENT_DESCRIPTION: usize = 64;

#[derive(Debug, Clone)]
pub struct SpawnAgentToolOptions {
    pub available_models: Vec<ModelPreset>,
    pub agent_type_description: String,
    pub expose_agent_type: bool,
    pub hide_agent_type_model_reasoning: bool,
    pub expose_spawn_agent_model_overrides: bool,
    pub expose_service_tier: bool,
    pub expose_environment_ids: bool,
    pub multi_agent_version: MultiAgentVersion,
    pub model_catalog_in_context: bool,
    pub hide_model_catalog_in_context: bool,
    pub usage_hint_text: Option<String>,
    pub child_report_mode: ChildReportMode,
    /// Subagents report through `report_to_parent`; adds the matching guidance. The parameters stay
    /// upstream's because the server validates reserved collaboration tool schemas.
    pub typed_reports: bool,
}

impl Default for SpawnAgentToolOptions {
    fn default() -> Self {
        Self {
            available_models: Vec::new(),
            agent_type_description: String::new(),
            expose_agent_type: true,
            hide_agent_type_model_reasoning: false,
            expose_spawn_agent_model_overrides: false,
            expose_service_tier: false,
            expose_environment_ids: false,
            multi_agent_version: MultiAgentVersion::Disabled,
            model_catalog_in_context: false,
            hide_model_catalog_in_context: false,
            usage_hint_text: None,
            child_report_mode: ChildReportMode::WaitAgent,
            typed_reports: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitAgentTimeoutOptions {
    pub default_timeout_ms: i64,
    pub min_timeout_ms: i64,
    pub max_timeout_ms: i64,
}

impl Default for WaitAgentTimeoutOptions {
    fn default() -> Self {
        Self {
            default_timeout_ms: super::multi_agents_common::DEFAULT_WAIT_TIMEOUT_MS,
            min_timeout_ms: super::multi_agents_common::MIN_WAIT_TIMEOUT_MS,
            max_timeout_ms: super::multi_agents_common::MAX_WAIT_TIMEOUT_MS,
        }
    }
}

pub fn create_spawn_agent_tool_v1(options: SpawnAgentToolOptions) -> ToolSpec {
    let available_models_description = (!options.model_catalog_in_context
        && !options.hide_agent_type_model_reasoning)
        .then(|| {
            spawn_agent_models_description(&options.available_models, options.multi_agent_version)
        });
    let inherited_model_guidance =
        (!options.hide_agent_type_model_reasoning).then_some(SPAWN_AGENT_INHERITED_MODEL_GUIDANCE);
    let return_value_description =
        "Returns the spawned agent id plus the user-facing nickname when available.";
    let mut properties = spawn_agent_common_properties_v1(&options.agent_type_description);
    if !options.expose_agent_type {
        properties.remove("agent_type");
    }
    if options.hide_agent_type_model_reasoning {
        hide_spawn_agent_metadata_options(&mut properties);
    } else if options.expose_service_tier {
        properties.insert("service_tier".to_string(), spawn_service_tier_schema());
    }

    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "spawn_agent".to_string(),
            description: spawn_agent_tool_description(
                available_models_description.as_deref(),
                options.model_catalog_in_context,
                (!options.hide_agent_type_model_reasoning
                    && !options.hide_model_catalog_in_context)
                    .then_some(SPAWN_AGENT_MODEL_CATALOG_GUIDANCE),
                inherited_model_guidance,
                return_value_description,
                options.usage_hint_text,
            ),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
            output_schema: Some(spawn_agent_output_schema_v1().into()),
        })],
    })
}

pub fn create_spawn_agent_tool_v2(
    options: SpawnAgentToolOptions,
    description_override: Option<&str>,
) -> ToolSpec {
    let available_models_description = (!options.model_catalog_in_context
        && options.expose_spawn_agent_model_overrides)
        .then(|| {
            spawn_agent_models_description(&options.available_models, options.multi_agent_version)
        });
    let inherited_model_guidance = if options.model_catalog_in_context {
        options
            .expose_spawn_agent_model_overrides
            .then_some(SPAWN_AGENT_INHERITED_MODEL_GUIDANCE_V2)
    } else {
        (options.expose_spawn_agent_model_overrides && !options.hide_agent_type_model_reasoning)
            .then_some(SPAWN_AGENT_INHERITED_MODEL_GUIDANCE)
    };
    let mut properties = spawn_agent_common_properties_v2(&options.agent_type_description);
    if options.expose_environment_ids {
        properties.insert(
            "environment_ids".to_string(),
            JsonSchema::array(
                JsonSchema::string(/*description*/ None),
                Some("Limit the child and its descendants to these ready, inheritable environment IDs. Omit to inherit as usual. An empty list grants no execution environments.".to_string()),
            ),
        );
    }
    if !options.expose_agent_type {
        properties.remove("agent_type");
    }
    if !options.expose_spawn_agent_model_overrides {
        properties.remove("model");
        properties.remove("reasoning_effort");
    } else if options.expose_service_tier {
        properties.insert("service_tier".to_string(), spawn_service_tier_schema());
    }
    properties.insert(
        "task_name".to_string(),
        JsonSchema::string(Some(
            "Task name for the new agent. Use lowercase letters, digits, and underscores."
                .to_string(),
        )),
    );

    ToolSpec::Function(ResponsesApiTool {
        name: "spawn_agent".to_string(),
        description: spawn_agent_tool_description_v2(
            available_models_description.as_deref(),
            options.model_catalog_in_context,
            (options.expose_spawn_agent_model_overrides && !options.hide_model_catalog_in_context)
                .then_some(SPAWN_AGENT_MODEL_CATALOG_GUIDANCE),
            inherited_model_guidance,
            options.child_report_mode.spawn_agent_guidance(),
            options.typed_reports,
            options.usage_hint_text,
            description_override,
        ),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["task_name".to_string(), "message".to_string()]),
            Some(false.into()),
        ),
        output_schema: Some(
            spawn_agent_output_schema_v2(options.hide_agent_type_model_reasoning).into(),
        ),
    })
}

pub fn create_send_input_tool_v1() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::string(Some("Agent id to message (from spawn_agent).".to_string())),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Legacy plain-text message to send to the agent. Use either message or items."
                    .to_string(),
            )),
        ),
        ("items".to_string(), create_collab_input_items_schema()),
        (
            "interrupt".to_string(),
            JsonSchema::boolean(Some(
                "True interrupts the current task and handles this message immediately; false or omitted queues it."
                    .to_string(),
            )),
        ),
    ]);

    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "send_input".to_string(),
            description: "Send a message to an existing agent. Use interrupt=true to redirect work immediately. You should reuse the agent by send_input if you believe your assigned task is highly dependent on the context of a previous task."
                .to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
            output_schema: Some(send_input_output_schema().into()),
        })],
    })
}

const SPAWN_AGENT_TYPED_REPORTS_GUIDANCE: &str = "An agent's lifetime comes from its agent type and defaults to `task`: a `task` agent is closed after its final report. To keep an agent's context across several tasks, use an agent type listed with lifetime `persistent`, if any. For new work, spawn a fresh agent with a self-contained brief instead of following up with a finished one. A child that reports `BLOCKED` waits for your followup_task with instructions. To ask a running child a question, use send_message; it replies with an `ANSWER` message.";

/// `send_message` text for sibling and descendant messaging under the ancestor-only wake rule.
const SEND_MESSAGE_DESCRIPTION: &str = "Send a message to an existing agent. The message will be delivered promptly. Does not trigger a new turn: an idle target reads it at its next turn. Use this to share notes with sibling or cousin agents, which cannot start turns in each other.";
/// Added to `send_message` and `followup_task` under typed reports.
const TYPED_REPORTS_MESSAGE_DESCRIPTION_SUFFIX: &str = " A subagent cannot send its parent or other ancestors free-form messages; it uses `report_to_parent` instead. To ask a running descendant a question, use send_message; it replies with report_to_parent(kind=\"answer\").";
/// `followup_task` text under the ancestor-only wake rule.
const FOLLOWUP_TASK_DESCRIPTION: &str = "Send a follow-up task to an existing non-root descendant agent and trigger a turn if it is idle. Only an ancestor (parent, grandparent, or root) can follow up with an agent; use send_message to reach a sibling, cousin, or ancestor. If the target is already running, deliver the task promptly at message boundaries while sampling, or after the pending tool call completes.";
/// `followup_task` text under the ancestor-only wake rule with typed reports.
const TYPED_REPORTS_FOLLOWUP_TASK_DESCRIPTION: &str = "Send a follow-up task to an existing non-root descendant agent and trigger a turn if it is idle. Only an ancestor (parent, grandparent, or root) can follow up with an agent; use send_message to reach a sibling or cousin. Use it to resume a child that reported BLOCKED or a `persistent` child; a `task` child is closed after its final report, so spawn a fresh agent for new work. If the target is already running, deliver the task promptly at message boundaries while sampling, or after the pending tool call completes.";

/// `send_message` description for the configured wake and report rules.
pub(crate) fn send_message_description(sibling_wake: bool, typed_reports: bool) -> String {
    let base = if sibling_wake {
        SIBLING_WAKE_SEND_MESSAGE_DESCRIPTION
    } else {
        SEND_MESSAGE_DESCRIPTION
    };
    if typed_reports {
        format!("{base}{TYPED_REPORTS_MESSAGE_DESCRIPTION_SUFFIX}")
    } else {
        base.to_string()
    }
}

/// `followup_task` description for the configured wake and report rules.
pub(crate) fn followup_task_description(sibling_wake: bool, typed_reports: bool) -> String {
    match (sibling_wake, typed_reports) {
        (false, false) => FOLLOWUP_TASK_DESCRIPTION.to_string(),
        (false, true) => TYPED_REPORTS_FOLLOWUP_TASK_DESCRIPTION.to_string(),
        (true, false) => SIBLING_WAKE_FOLLOWUP_TASK_DESCRIPTION.to_string(),
        (true, true) => format!(
            "{SIBLING_WAKE_FOLLOWUP_TASK_DESCRIPTION}{TYPED_REPORTS_MESSAGE_DESCRIPTION_SUFFIX}"
        ),
    }
}

/// Name of the typed-report tool. It is a plain top-level function, never namespaced: the server
/// accepts only its own configured tools in the reserved `collaboration` namespace.
pub(crate) const REPORT_TOOL_NAME: &str = "report_to_parent";

/// `report_to_parent` description; the tool exists only for subagents under typed reports.
const REPORT_DESCRIPTION: &str = "Report to your parent. This is the only way to message your parent or other ancestors. Use it only for these three reasons, and never for progress updates:\n- `blocked`: you hit something unexpected and need instructions to continue. Your turn ends and you wait; your parent replies with a follow-up.\n- `answer`: reply to a question an ancestor sent you while you work. Allowed only when an ancestor message is waiting for an answer; your turn continues. Use `to` to choose which ancestor to answer, or omit it to answer the oldest outstanding message.\n- `final`: your task is done. Include everything your parent needs: what you did, results, and anything useful. Your turn ends, and unless you were spawned as `persistent` you are closed.\nEnding your turn without calling report_to_parent delivers your last message as your final report.";

pub fn create_report_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "kind".to_string(),
            JsonSchema::string_enum(
                vec![json!("blocked"), json!("answer"), json!("final")],
                Some("Why you are reporting: `blocked`, `answer`, or `final`.".to_string()),
            ),
        ),
        (
            "message".to_string(),
            // Plaintext: the server encrypts only its own reviewed collaboration parameters.
            JsonSchema::string(Some(
                "The report: your question or blocker, your answer, or your final result."
                    .to_string(),
            )),
        ),
        (
            "to".to_string(),
            JsonSchema::string(Some(
                "For `answer` only: full ancestor agent path whose outstanding question you are answering. Omit to answer the oldest outstanding message. Ignored for `blocked` and `final`."
                    .to_string(),
            )),
        ),
    ]);
    ToolSpec::Function(ResponsesApiTool {
        name: REPORT_TOOL_NAME.to_string(),
        description: REPORT_DESCRIPTION.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["kind".to_string(), "message".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

/// Fork-owned top-level tool; the reserved `collaboration` namespace rejects new tools.
pub(crate) const CLOSE_AGENTS_TOOL_NAME: &str = "close_agents";
/// The `close_agents` target that selects every idle descendant.
pub(crate) const CLOSE_AGENTS_IDLE_TARGET: &str = "idle";
const CLOSE_AGENTS_DESCRIPTION: &str = "Close agents you spawned, and their descendants, once you no longer need them. Closing is permanent: a closed agent cannot be messaged or resumed, and anything still running in it is stopped. Open agents count toward the concurrency limit until closed, including idle agents whose runtime is unloaded (`list_agents` status \"unloaded\"). Pass task names or paths from `spawn_agent`/`list_agents`, or exactly `[\"idle\"]` to close every idle descendant whose own descendants are idle too (an agent named `idle` is closed by its full path). Returns the closed agents with their previous status, and any targets that failed.";

pub fn create_close_agents_tool() -> ToolSpec {
    let properties = BTreeMap::from([(
        "targets".to_string(),
        JsonSchema::array(
            JsonSchema::string(/*description*/ None),
            Some(
                "Task names or paths of descendants to close, or [\"idle\"] for every idle descendant."
                    .to_string(),
            ),
        ),
    )]);
    ToolSpec::Function(ResponsesApiTool {
        name: CLOSE_AGENTS_TOOL_NAME.to_string(),
        description: CLOSE_AGENTS_DESCRIPTION.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["targets".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

/// Fork-owned top-level tool; the reserved `collaboration` namespace rejects new tools.
pub(crate) const GET_CONTEXT_COMPOSITION_TOOL_NAME: &str = "get_context_composition";
const GET_CONTEXT_COMPOSITION_DESCRIPTION: &str = "Inspect a bounded, side-effect-free context composition snapshot for yourself or an open direct/transitive descendant. Separates current materialized history composition (local coarse estimate by stable response-item category, capped at 12 categories), the immutable sealed prefix retained by Shake, the last captured prepared-request / provider-usage observation (preserving original timestamps and staleness), and optional prospective Shake savings computed on a copied history only when explicitly requested. Never mutates history, watermarks, or artifacts, never loads unloaded runtimes, and never starts a turn or model call.";

pub fn create_get_context_composition_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::string(Some(
                "Optional relative or canonical task name (or thread id) of yourself or an open direct/transitive descendant. Omit to inspect the calling session."
                    .to_string(),
            )),
        ),
        (
            "include_prospective_shake".to_string(),
            JsonSchema::boolean(Some(
                "When true, also estimate hypothetical Shake savings on a copy of materialized history starting at the captured sealed watermark, without writing artifacts or mutating history. Defaults to false."
                    .to_string(),
            )),
        ),
        (
            "shake_mode".to_string(),
            JsonSchema::string_enum(
                vec![json!("elide"), json!("images"), json!("thinking")],
                Some(
                    "Shake mode to estimate when include_prospective_shake is true (`elide`, `images`, or `thinking`). Defaults to `elide`."
                        .to_string(),
                ),
            ),
        ),
    ]);
    ToolSpec::Function(ResponsesApiTool {
        name: GET_CONTEXT_COMPOSITION_TOOL_NAME.to_string(),
        description: GET_CONTEXT_COMPOSITION_DESCRIPTION.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
        output_schema: Some(get_context_composition_output_schema().into()),
    })
}

fn get_context_composition_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent_name": {
                "type": "string",
                "description": "Canonical task name for the inspected agent when available, otherwise its thread id."
            },
            "target_status": {
                "type": "string",
                "enum": ["loaded_active", "loaded_idle", "unloaded"],
                "description": "Runtime state of the target at capture time. Unloaded targets are not reloaded."
            },
            "observed_at": {
                "type": "integer",
                "description": "Unix seconds when this inspection snapshot was captured."
            },
            "composition": {
                "type": ["object", "null"],
                "description": "Bounded aggregate breakdown of current materialized history items (local coarse estimate, never exact provider tokens). Omitted when unloaded.",
                "properties": {
                    "scope": { "type": "string", "enum": ["materialized_history"] },
                    "basis": { "type": "string", "enum": ["local_estimate"] },
                    "total_items": { "type": "integer", "minimum": 0 },
                    "total_estimated_tokens": { "type": "integer", "minimum": 0 },
                    "categories": {
                        "type": "array",
                        "maxItems": 12,
                        "items": {
                            "type": "object",
                            "properties": {
                                "category": { "type": "string" },
                                "item_count": { "type": "integer", "minimum": 0 },
                                "estimated_tokens": { "type": "integer", "minimum": 0 }
                            },
                            "required": ["category", "item_count", "estimated_tokens"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["scope", "basis", "total_items", "total_estimated_tokens", "categories"],
                "additionalProperties": false
            },
            "sealed_prefix": {
                "type": ["object", "null"],
                "description": "Immutable sealed prefix retained by Shake, reported separately from total composition. Counts are omitted when the stored seal is invalid.",
                "properties": {
                    "scope": { "type": "string", "enum": ["materialized_history"] },
                    "basis": { "type": "string", "enum": ["local_estimate"] },
                    "valid": { "type": "boolean" },
                    "sealed_item_count": { "type": ["integer", "null"], "minimum": 0 },
                    "sealed_estimated_tokens": { "type": ["integer", "null"], "minimum": 0 },
                    "unsealed_item_count": { "type": ["integer", "null"], "minimum": 0 },
                    "unsealed_estimated_tokens": { "type": ["integer", "null"], "minimum": 0 }
                },
                "required": ["scope", "basis", "valid"],
                "additionalProperties": false
            },
            "prepared_request": {
                "type": ["object", "null"],
                "description": "Last captured prepared-request / provider-usage observation without refreshing. Omitted when no prepared request has been captured.",
                "properties": {
                    "scope": { "type": "string", "enum": ["prepared_request"] },
                    "basis": { "type": "string", "enum": ["usage", "estimate"] },
                    "provider_status": { "type": "string", "enum": ["current", "stale", "unavailable"] },
                    "active_tokens": { "type": "integer" },
                    "prepared_request_tokens": { "type": ["integer", "null"] },
                    "model_window_tokens": { "type": ["integer", "null"] },
                    "selected_model": { "type": ["string", "null"], "maxLength": 128 },
                    "child_policy_enabled": { "type": ["boolean", "null"] },
                    "child_active_cap_tokens": { "type": ["integer", "null"] },
                    "captured_at": { "type": ["integer", "null"] },
                    "provider_usage_at": { "type": ["integer", "null"] },
                    "estimated_tokens_since_provider_usage": { "type": ["integer", "null"] },
                    "last_reduction": { "type": ["object", "null"] }
                },
                "required": ["scope", "basis", "provider_status", "active_tokens"],
                "additionalProperties": false
            },
            "prospective_shake": {
                "type": ["object", "null"],
                "description": "Optional hypothetical Shake savings computed on a copied history when include_prospective_shake is true. Omitted otherwise.",
                "properties": {
                    "mode": { "type": "string", "enum": ["elide", "images", "thinking"] },
                    "scope": { "type": "string", "enum": ["materialized_history"] },
                    "basis": { "type": "string", "enum": ["local_estimate"] },
                    "watermark": { "type": ["integer", "null"], "minimum": 0 },
                    "estimated_tokens_before": { "type": ["integer", "null"], "minimum": 0 },
                    "estimated_tokens_after": { "type": ["integer", "null"], "minimum": 0 },
                    "estimated_removable_tokens": { "type": ["integer", "null"], "minimum": 0 },
                    "tool_outputs_elidable": { "type": ["integer", "null"], "minimum": 0 },
                    "text_blocks_elidable": { "type": ["integer", "null"], "minimum": 0 },
                    "images_droppable": { "type": ["integer", "null"], "minimum": 0 },
                    "thinking_blocks_droppable": { "type": ["integer", "null"], "minimum": 0 },
                    "unavailable_reason": { "type": ["string", "null"] }
                },
                "required": ["mode", "scope", "basis"],
                "additionalProperties": false
            },
            "unavailable_reason": {
                "type": ["string", "null"],
                "description": "Present when composition is unavailable (for example, when an authorized descendant is unloaded)."
            }
        },
        "required": ["agent_name", "target_status", "observed_at"],
        "additionalProperties": false
    })
}

/// `send_message` description when `sibling_wake` lets any agent start a turn in another.
pub(crate) const SIBLING_WAKE_SEND_MESSAGE_DESCRIPTION: &str = "Send a message to an existing agent. The message will be delivered promptly. Does not trigger a new turn.";
/// `followup_task` description when `sibling_wake` lets any agent start a turn in another.
pub(crate) const SIBLING_WAKE_FOLLOWUP_TASK_DESCRIPTION: &str = "Send a follow-up task to an existing non-root target agent and trigger a turn if it is idle. If the target is already running, deliver the task promptly at message boundaries while sampling, or after the pending tool call completes.";

pub fn create_send_message_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::string(Some(
                "Relative or canonical task name to message (from spawn_agent).".to_string(),
            )),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Message text to queue on the target agent.".to_string(),
            ))
            .with_encrypted(),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "send_message".to_string(),
        description: send_message_description(
            /*sibling_wake*/ false, /*typed_reports*/ true,
        ),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["target".to_string(), "message".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

pub fn create_followup_task_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::string(Some(
                "Agent id or canonical task name to send a follow-up task to (from spawn_agent)."
                    .to_string(),
            )),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Message text to send to the target agent.".to_string(),
            ))
            .with_encrypted(),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "followup_task".to_string(),
        description: followup_task_description(
            /*sibling_wake*/ false, /*typed_reports*/ true,
        ),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["target".to_string(), "message".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

pub fn create_resume_agent_tool() -> ToolSpec {
    let properties = BTreeMap::from([(
        "id".to_string(),
        JsonSchema::string(Some("Agent id to resume.".to_string())),
    )]);

    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "resume_agent".to_string(),
            description:
                "Resume a previously closed agent by id so it can receive send_input and wait_agent calls."
                    .to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["id".to_string()]), Some(false.into())),
            output_schema: Some(resume_agent_output_schema().into()),
        })],
    })
}

pub fn create_wait_agent_tool_v1(options: WaitAgentTimeoutOptions) -> ToolSpec {
    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "wait_agent".to_string(),
            description: "Wait for agents to reach a final status. Completed statuses may include the agent's final message. Returns empty status when timed out. Once the agent reaches a final status, a notification message will be received containing the same completed status."
                .to_string(),
            strict: false,
            defer_loading: None,
            parameters: wait_agent_tool_parameters_v1(options),
            output_schema: Some(wait_output_schema_v1().into()),
        })],
    })
}

pub fn create_wait_agent_tool_v2(options: WaitAgentTimeoutOptions) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: "wait_agent".to_string(),
        description: "Wait for a mailbox update from any live agent, including queued messages and final-status notifications. The wait also ends early when new user input is steered into the active turn. Does not return the content; returns either a summary of which agents have updates (if any), an interruption summary for steered input, or a timeout summary if no activity arrives before the deadline."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: wait_agent_tool_parameters_v2(options),
        output_schema: Some(wait_output_schema_v2().into()),
    })
}

pub fn create_list_agents_tool(child_report_mode: ChildReportMode) -> ToolSpec {
    let properties = BTreeMap::from([(
        "path_prefix".to_string(),
        JsonSchema::string(Some(
            "Task-path prefix filter without a trailing slash. Omit to list all live agents."
                .to_string(),
        )),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: "list_agents".to_string(),
        description: child_report_mode.list_agents_description().to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
        output_schema: Some(list_agents_output_schema().into()),
    })
}

pub fn create_close_agent_tool_v1() -> ToolSpec {
    let properties = BTreeMap::from([(
        "target".to_string(),
        JsonSchema::string(Some("Agent id to close (from spawn_agent).".to_string())),
    )]);

    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "close_agent".to_string(),
            description: "Close an agent and any open descendants when they are no longer needed, and return the target agent's previous status before shutdown was requested. Completed agents remain open and count toward the concurrency limit until closed. Don't keep agents open for too long if they are not needed anymore.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
            output_schema: Some(
                agent_previous_status_output_schema(
                    "The agent status observed before shutdown was requested.",
                )
                .into(),
            ),
        })],
    })
}

pub fn create_stop_agent_tool() -> ToolSpec {
    let properties = BTreeMap::from([(
        "target".to_string(),
        JsonSchema::string(Some(
            "Relative or canonical task name of the worker to stop.".to_string(),
        )),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: "stop_agent".to_string(),
        description: "Stop a worker's current turn and release its slot. A message resumes the worker. If one is already queued, the worker can reclaim the slot immediately. Target your own path to finish after this batch unless new input is waiting or a send failed.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
        output_schema: None,
    })
}

pub fn create_interrupt_agent_tool_v2() -> ToolSpec {
    let properties = BTreeMap::from([(
        "target".to_string(),
        JsonSchema::string(Some(
            "Agent id or canonical task name to interrupt (from spawn_agent).".to_string(),
        )),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: "interrupt_agent".to_string(),
        description: "Interrupt an agent's current turn, if any, and return its previous status. The agent remains available for messages and follow-up tasks.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
        output_schema: Some(
            agent_previous_status_output_schema(
                "The agent status observed before the interrupt request was handled.",
            )
            .into(),
        ),
    })
}

fn agent_status_output_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "string",
                "enum": ["pending_init", "running", "interrupted", "shutdown", "not_found"]
            },
            {
                "type": "object",
                "properties": {
                    "completed": {
                        "type": ["string", "null"]
                    }
                },
                "required": ["completed"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "errored": {
                        "type": "string"
                    }
                },
                "required": ["errored"],
                "additionalProperties": false
            }
        ]
    })
}

fn spawn_agent_output_schema_v1() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent_id": {
                "type": "string",
                "description": "Thread identifier for the spawned agent."
            },
            "nickname": {
                "type": ["string", "null"],
                "description": "User-facing nickname for the spawned agent when available."
            }
        },
        "required": ["agent_id", "nickname"],
        "additionalProperties": false
    })
}

fn spawn_agent_output_schema_v2(hide_agent_metadata: bool) -> Value {
    if hide_agent_metadata {
        return json!({
            "type": "object",
            "properties": {
                "task_name": {
                    "type": "string",
                    "description": "Canonical task name for the spawned agent."
                }
            },
            "required": ["task_name"],
            "additionalProperties": false
        });
    }

    json!({
        "type": "object",
        "properties": {
            "task_name": {
                "type": "string",
                "description": "Canonical task name for the spawned agent."
            },
            "nickname": {
                "type": ["string", "null"],
                "description": "User-facing nickname for the spawned agent when available."
            }
        },
        "required": ["task_name", "nickname"],
        "additionalProperties": false
    })
}

fn send_input_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "submission_id": {
                "type": "string",
                "description": "Identifier for the queued input submission."
            }
        },
        "required": ["submission_id"],
        "additionalProperties": false
    })
}

fn list_agents_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agents": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "agent_name": {
                            "type": "string",
                            "description": "Canonical task name for the agent when available, otherwise the agent id."
                        },
                        "agent_status": {
                            "description": "Status of the agent. \"unloaded\" means it is open and idle with its runtime unloaded; a message or follow-up reloads it.",
                            "oneOf": [
                                agent_status_output_schema(),
                                { "type": "string", "enum": ["unloaded"] }
                            ]
                        },
                        "context": {
                            "type": ["object", "null"],
                            "description": "Active context tokens. basis \"usage\": provider measurement plus estimated newer context; \"estimate\": local estimate. Optional selected_model, child_policy_enabled, child_active_cap_tokens and model_window_tokens describe the prepared request. observed_at and provider_usage_at are original Unix seconds; missing values are unavailable. last_reduction is the last automatic reduction ({at, before_tokens, after_tokens|null, outcome: shaken|compacted|insufficient|failed|cancelled}) or null. Null when runtime data is unavailable.",
                            "properties": {
                                "active_tokens": { "type": "integer" },
                                "basis": { "type": "string", "enum": ["usage", "estimate"] },
                                "last_reduction": { "type": ["object", "null"] },
                                "selected_model": { "type": ["string", "null"], "maxLength": 128 },
                                "child_policy_enabled": { "type": ["boolean", "null"] },
                                "child_active_cap_tokens": { "type": ["integer", "null"] },
                                "model_window_tokens": { "type": ["integer", "null"] },
                                "observed_at": { "type": ["integer", "null"] },
                                "provider_usage_at": { "type": ["integer", "null"] }
                            }
                        },
                        "pending_work": {
                            "type": ["object", "null"],
                            "description": "Finite yielded jobs retained until their owner accepts the result. Includes running and ready jobs; excludes services. Null means runtime data is unavailable. This metadata does not change agent_status.",
                            "properties": {
                                "count": { "type": "integer", "minimum": 0 },
                                "jobs": {
                                    "type": "array",
                                    "maxItems": 64,
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "id": { "type": "string" },
                                            "call_id": { "type": "string" },
                                            "title": { "type": ["string", "null"], "maxLength": 160 },
                                            "command": { "type": ["string", "null"], "maxLength": 512 },
                                            "process_id": { "type": ["string", "null"] },
                                            "cell_id": { "type": ["string", "null"] },
                                            "ready": {
                                                "type": "boolean",
                                                "description": "False while running; true when the result is ready for its owner to accept."
                                            }
                                        },
                                        "required": ["id", "call_id", "title", "command", "process_id", "cell_id", "ready"],
                                        "additionalProperties": false
                                    }
                                }
                            },
                            "required": ["count", "jobs"],
                            "additionalProperties": false
                        }
                    },
                    "required": ["agent_name", "agent_status", "context", "pending_work"],
                    "additionalProperties": false
                },
                "description": "The root and every open agent in the current root thread tree, loaded or not."
            }
        },
        "required": ["agents"],
        "additionalProperties": false
    })
}

fn resume_agent_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": agent_status_output_schema()
        },
        "required": ["status"],
        "additionalProperties": false
    })
}

fn wait_output_schema_v1() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "object",
                "description": "Final statuses keyed by agent id.",
                "additionalProperties": agent_status_output_schema()
            },
            "timed_out": {
                "type": "boolean",
                "description": "Whether the wait call returned due to timeout before any agent reached a final status."
            }
        },
        "required": ["status", "timed_out"],
        "additionalProperties": false
    })
}

fn wait_output_schema_v2() -> Value {
    json!({
        "type": "object",
        "properties": {
            "message": {
                "type": "string",
                "description": "Brief wait summary without the agent's final content, including any timeout adjustment."
            },
            "timed_out": {
                "type": "boolean",
                "description": "Whether the wait call returned because no mailbox update arrived before the timeout."
            }
        },
        "required": ["message", "timed_out"],
        "additionalProperties": false
    })
}

fn agent_previous_status_output_schema(previous_status_description: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "previous_status": {
                "description": previous_status_description,
                "allOf": [agent_status_output_schema()]
            }
        },
        "required": ["previous_status"],
        "additionalProperties": false
    })
}

fn create_collab_input_items_schema() -> JsonSchema {
    let properties = BTreeMap::from([
        (
            "type".to_string(),
            JsonSchema::string(Some(
                "Input item type: text, image, local_image, audio, local_audio, skill, or mention."
                    .to_string(),
            )),
        ),
        (
            "text".to_string(),
            JsonSchema::string(Some("Text content when type is text.".to_string())),
        ),
        (
            "image_url".to_string(),
            JsonSchema::string(Some("Image URL when type is image.".to_string())),
        ),
        (
            "audio_url".to_string(),
            JsonSchema::string(Some("Audio data URL when type is audio.".to_string())),
        ),
        (
            "path".to_string(),
            JsonSchema::string(Some(
                "Path when type is local_image/local_audio/skill, or structured mention target such as app://<connector-id> or plugin://<plugin-name>@<marketplace-name> when type is mention."
                    .to_string(),
            )),
        ),
        (
            "name".to_string(),
            JsonSchema::string(Some("Display name when type is skill or mention.".to_string())),
        ),
    ]);

    JsonSchema::array(JsonSchema::object(properties, /*required*/ None, Some(false.into())), Some(
            "Structured input items. Use this to pass explicit mentions (for example app:// connector paths)."
                .to_string(),
        ))
}

fn spawn_service_tier_schema() -> JsonSchema {
    JsonSchema::string(Some(
        "Service tier override for this agent. Use `default` or a tier supported by its model. Omit unless explicitly requested.".to_string(),
    ))
}

fn spawn_agent_common_properties_v1(agent_type_description: &str) -> BTreeMap<String, JsonSchema> {
    BTreeMap::from([
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Initial plain-text task for the new agent. Use either message or items."
                    .to_string(),
            )),
        ),
        ("items".to_string(), create_collab_input_items_schema()),
        (
            "agent_type".to_string(),
            JsonSchema::string(Some(format!(
                "{SPAWN_AGENT_TYPE_OVERRIDE_DESCRIPTION_V1}\n{agent_type_description}"
            ))),
        ),
        (
            "fork_context".to_string(),
            JsonSchema::boolean(Some(
                "True forks the current thread history into the new agent; false or omitted starts with only the initial prompt."
                    .to_string(),
            )),
        ),
        (
            "model".to_string(),
            JsonSchema::string(Some(
                SPAWN_AGENT_MODEL_OVERRIDE_DESCRIPTION.to_string(),
            )),
        ),
        (
            "reasoning_effort".to_string(),
            JsonSchema::string(Some(
                "Reasoning effort override for the new agent. Omit to inherit the parent effort."
                    .to_string(),
            )),
        ),
    ])
}

fn spawn_agent_common_properties_v2(agent_type_description: &str) -> BTreeMap<String, JsonSchema> {
    BTreeMap::from([
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Initial plain-text task for the new agent.".to_string(),
            ))
            .with_encrypted(),
        ),
        (
            "agent_type".to_string(),
            JsonSchema::string(Some(format!(
                "Agent type override for the new agent. Omit unless explicitly asked. The selected role applies regardless of how much parent history is inherited.\n{agent_type_description}"
            ))),
        ),
        (
            "fork_turns".to_string(),
            JsonSchema::string(Some(
                "Parent history to inherit. Defaults to `none`: the new agent starts without parent history, so put the context it needs in `message`. Use `all` to copy your full history. Only `all` and `none` are supported.".to_string(),
            )),
        ),
        (
            "model".to_string(),
            JsonSchema::string(Some(
                SPAWN_AGENT_MODEL_OVERRIDE_DESCRIPTION.to_string(),
            )),
        ),
        (
            "reasoning_effort".to_string(),
            JsonSchema::string(Some(
                "Reasoning effort override for the new agent. Omit to inherit the parent effort."
                    .to_string(),
            )),
        ),
    ])
}

fn hide_spawn_agent_metadata_options(properties: &mut BTreeMap<String, JsonSchema>) {
    properties.remove("agent_type");
    properties.remove("model");
    properties.remove("reasoning_effort");
}

fn spawn_agent_tool_description(
    available_models_description: Option<&str>,
    model_catalog_in_context: bool,
    model_catalog_guidance: Option<&str>,
    inherited_model_guidance: Option<&str>,
    return_value_description: &str,
    usage_hint_text: Option<String>,
) -> String {
    let model_catalog_guidance = model_catalog_guidance.unwrap_or_default();
    let inherited_model_guidance = inherited_model_guidance.unwrap_or_default();

    let tool_description = if model_catalog_in_context {
        format!(
            r#"
        Spawn a sub-agent for a well-scoped task. {return_value_description} {inherited_model_guidance}
{model_catalog_guidance}"#
        )
    } else {
        let available_models_description = available_models_description.unwrap_or_default();
        format!(
            r#"
        {available_models_description}
        Spawn a sub-agent for a well-scoped task. {return_value_description} {inherited_model_guidance}"#
        )
    };

    if let Some(usage_hint_text) = usage_hint_text {
        return format!(
            r#"
        {tool_description}
{usage_hint_text}"#
        );
    }
    let agent_role_usage_hint = if model_catalog_in_context {
        ""
    } else if available_models_description.is_some() {
        "\nAgent-role guidance below only helps choose which agent to use after spawning is already authorized; it never authorizes spawning by itself."
    } else {
        "\n"
    };
    format!(
        r#"
        {tool_description}
This spawn_agent tool provides you access to sub-agents that inherit your current model by default. Do not set the `model` field unless the user explicitly asks for a different model. You should follow the rules and guidelines below to use this tool.

Do not spawn sub-agents unless the user or applicable AGENTS.md/skill instructions explicitly ask for sub-agents, delegation, or parallel agent work.
Requests for depth, thoroughness, research, investigation, or detailed codebase analysis do not count as permission to spawn.{agent_role_usage_hint}

### When to delegate vs. do the subtask yourself
- First, quickly analyze the overall user task and form a succinct high-level plan. Identify which tasks are immediate blockers on the critical path, and which tasks are sidecar tasks that are needed but can run in parallel without blocking the next local step. As part of that plan, explicitly decide what immediate task you should do locally right now. Do this planning step before delegating to agents so you do not hand off the immediate blocking task to a submodel and then waste time waiting on it.
- Use a subagent when a subtask is easy enough for it to handle and can run in parallel with your local work. Prefer delegating concrete, bounded sidecar tasks that materially advance the main task without blocking your immediate next local step.
- Do urgent blocking work locally when your immediate next step depends on its result. If the very next action is blocked on that task, the main rollout should usually do it itself to keep the critical path moving.
- Keep work local when the subtask is too difficult to delegate well and when it is tightly coupled, urgent, or likely to block your immediate next step.

### Designing delegated subtasks
- Subtasks must be concrete, well-defined, and self-contained.
- Delegated subtasks must materially advance the main task.
- Give the main rollout and each delegated subtask distinct, non-overlapping work.
- Issue one delegate call per unresolved thread; add another only when the new delegated task is genuinely different and necessary.
- Narrow the delegated ask to the concrete output you need next.
- For coding tasks, prefer delegating concrete code-change worker subtasks over read-only explorer analysis when the subagent can make a bounded patch in a clear write scope.
- When delegating coding work, instruct the submodel to edit files directly in its forked workspace and list the file paths it changed in the final answer.
- For code-edit subtasks, decompose work so each delegated task has a disjoint write set.

### After you delegate
- When the next critical-path step needs a subagent's result and no independent work remains, use the blocking wait_agent result collector.
- Leave delegated subagent tasks to the subagent; spend your time integrating results or tackling non-overlapping work.
- While the subagent is running in the background, do meaningful non-overlapping work immediately.
- When a delegated coding task returns, quickly review the uploaded changes, then integrate or refine them.

### Parallel delegation patterns
- Run multiple independent information-seeking subtasks in parallel when you have distinct questions that can be answered independently.
- Split implementation into disjoint codebase slices and spawn multiple agents for them in parallel when the write scopes do not overlap.
- Delegate verification only when it can run in parallel with ongoing implementation and is likely to catch a concrete risk before final integration.
- The key is to find opportunities to spawn multiple independent subtasks in parallel within the same round, while ensuring each subtask is well-defined, self-contained, and materially advances the main task."#
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_agent_tool_description_v2(
    available_models_description: Option<&str>,
    model_catalog_in_context: bool,
    model_catalog_guidance: Option<&str>,
    inherited_model_guidance: Option<&str>,
    child_report_guidance: Option<&str>,
    typed_reports: bool,
    usage_hint_text: Option<String>,
    description: Option<&str>,
) -> String {
    let model_catalog_guidance = model_catalog_guidance.unwrap_or_default();
    let inherited_model_guidance = inherited_model_guidance.unwrap_or_default();
    let child_report_guidance = child_report_guidance
        .into_iter()
        .chain(typed_reports.then_some(SPAWN_AGENT_TYPED_REPORTS_GUIDANCE))
        .map(|guidance| format!("\n\n{guidance}"))
        .collect::<String>();
    let child_messages = if typed_reports {
        "It reports to you only through its `report_to_parent` tool: a final report when it finishes, a blocked report when it needs instructions, or an answer to a question you sent it."
    } else {
        "It will be able to send you and other running agents messages, and its final answer will be provided to you when it finishes."
    };

    let (catalog_prefix, catalog_suffix) = if model_catalog_in_context {
        (String::new(), format!("\n{model_catalog_guidance}"))
    } else {
        let available_models_description = available_models_description.unwrap_or_default();
        (
            format!("        {available_models_description}\n"),
            String::new(),
        )
    };
    let tool_description = if let Some(description) = description {
        format!(
            r#"
{catalog_prefix}        {description}
{inherited_model_guidance}{catalog_suffix}{child_report_guidance}"#
        )
    } else {
        format!(
            r#"
{catalog_prefix}        Spawns an agent to work on the specified task. If your current task is `/root/task1` and you spawn_agent with task_name "task_3" the agent will have canonical task name `/root/task1/task_3`.
You are then able to refer to this agent as `task_3` or `/root/task1/task_3` interchangeably. However an agent `/root/task2/task_3` would only be able to communicate with this agent via its canonical name `/root/task1/task_3`.
The spawned agent will have the same tools as you and the ability to spawn its own subagents.
{inherited_model_guidance}{catalog_suffix}
{child_messages}
The new agent's canonical task name will be provided to it along with the message.

Note that `fork_turns="none"` (the default) will not pass any surrounding context to the spawned subagent, which may cause the agent to lack the context it needs to complete its task, whereas `fork_turns="all"` will provide the subagent with all surrounding context.{child_report_guidance}"#
        )
    };

    if let Some(usage_hint_text) = usage_hint_text {
        return format!(
            r#"
        {tool_description}
{usage_hint_text}"#
        );
    }
    tool_description
}

pub(crate) fn spawn_agent_models_description(
    models: &[ModelPreset],
    multi_agent_version: MultiAgentVersion,
) -> String {
    let visible_models: Vec<&ModelPreset> = models
        .iter()
        .filter(|model| model.show_in_picker)
        .filter(|model| model_supports_multi_agent_backend(model, multi_agent_version))
        .take(MAX_SPAWN_AGENT_MODEL_OVERRIDES)
        .collect();
    if visible_models.is_empty() {
        return "No picker-visible model overrides are currently loaded.".to_string();
    }

    let model_descriptions = visible_models
        .into_iter()
        .map(|model| {
            let default_reasoning_effort = &model.default_reasoning_effort;
            let efforts = model
                .supported_reasoning_efforts
                .iter()
                .map(|preset| {
                    let effort = preset.effort.as_str();
                    let effort = match effort
                        .char_indices()
                        .nth(MAX_REASONING_EFFORT_CHARS_IN_SPAWN_AGENT_DESCRIPTION)
                    {
                        Some((index, _)) => &effort[..index],
                        None => effort,
                    };
                    if &preset.effort == default_reasoning_effort {
                        format!("{effort} (default)")
                    } else {
                        effort.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let reasoning_efforts_suffix = if efforts.is_empty() {
                String::new()
            } else {
                format!(" Reasoning efforts: {efforts}.")
            };
            let service_tiers = model
                .service_tiers
                .iter()
                .map(|tier| tier.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let service_tiers_suffix = if service_tiers.is_empty() {
                String::new()
            } else {
                format!(" Service tiers: {service_tiers}.")
            };
            let model_slug = &model.model;
            let description = &model.description;
            format!(
                "- `{model_slug}`: {description}{reasoning_efforts_suffix}{service_tiers_suffix}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Available model overrides (optional; inherited parent model is preferred):\n{model_descriptions}"
    )
}

fn wait_agent_tool_parameters_v1(options: WaitAgentTimeoutOptions) -> JsonSchema {
    let properties = BTreeMap::from([
        (
            "targets".to_string(),
            JsonSchema::array(
                JsonSchema::string(/*description*/ None),
                Some(
                    "Agent ids to wait on. Pass multiple ids to wait for whichever finishes first."
                        .to_string(),
                ),
            ),
        ),
        (
            "timeout_ms".to_string(),
            JsonSchema::number(Some(format!(
                "Timeout in milliseconds. Defaults to {}, min {}, max {}. Use long timeouts (minutes); the call returns as soon as a target finishes.",
                options.default_timeout_ms, options.min_timeout_ms, options.max_timeout_ms,
            ))),
        ),
    ]);

    JsonSchema::object(
        properties,
        Some(vec!["targets".to_string()]),
        Some(false.into()),
    )
}

fn wait_agent_tool_parameters_v2(options: WaitAgentTimeoutOptions) -> JsonSchema {
    let properties = BTreeMap::from([(
        "timeout_ms".to_string(),
        JsonSchema::number(Some(format!(
            "Timeout in milliseconds. Defaults to {}, min {}, max {}.",
            options.default_timeout_ms, options.min_timeout_ms, options.max_timeout_ms,
        ))),
    )]);

    JsonSchema::object(properties, /*required*/ None, Some(false.into()))
}

#[cfg(test)]
#[path = "multi_agents_spec_tests.rs"]
mod tests;
