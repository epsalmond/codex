//! Bounded parent-to-descendant `shake_agent` and `compact_agent` tools.
//!
//! Caller identity is derived strictly from the trusted `ToolInvocation.session`.
//! Both tools verify same-runtime direct/transitive open descendant ownership via
//! `ancestry.rs`, never reload unloaded descendants, and route execution through
//! the target child's safe reduction boundaries without interrupting its active
//! assignment. They return a synchronous accepted/deferred acknowledgement and
//! deliver later completion as a bounded correlated result through the existing
//! attributed queue-only inter-agent path (separate from terminal report
//! publication, with no implicit new task or polling loop).

use std::collections::BTreeMap;

use codex_code_mode::CodeModeToolResult;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::ShakeMode;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolExecutorFuture;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use crate::agent::agent_resolver::resolve_agent_target;
use crate::agent::api::AgentTarget;
use crate::function_tool::FunctionCallError;
use crate::session::explicit_maintenance::ExplicitMaintenanceAcceptance;
use crate::session::explicit_maintenance::ExplicitMaintenanceOp;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::context_settings::bound_model_text;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

pub(crate) const SHAKE_AGENT_TOOL_NAME: &str = "shake_agent";
pub(crate) const COMPACT_AGENT_TOOL_NAME: &str = "compact_agent";

const MAINTENANCE_COMPLETION_NOTE: &str = "Accepted without interrupting active work. Completion arrives as a correlated queue-only inter-agent message; do not poll.";

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShakeAgentArgs {
    target: String,
    #[serde(default, deserialize_with = "present")]
    mode: Option<String>,
    #[serde(default, deserialize_with = "present")]
    preview: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    expected_fingerprint: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactAgentArgs {
    target: String,
}

#[derive(Serialize)]
struct MaintenanceAcceptedPayload {
    request_id: String,
    target: String,
    operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'static str>,
    accepted: bool,
    state: ExplicitMaintenanceAcceptance,
    note: &'static str,
}

#[derive(Serialize)]
struct ShakePreviewPayload {
    target: String,
    operation: &'static str,
    mode: &'static str,
    preview: bool,
    fingerprint: String,
    tokens_before: i64,
    tokens_after: i64,
    tool_outputs: u32,
    text_blocks: u32,
    images: u32,
    thinking_blocks: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable_reason: Option<String>,
}

struct BoundedJsonOutput {
    value: Value,
    rendered: String,
}

impl BoundedJsonOutput {
    fn from_serializable<T: Serialize>(payload: &T) -> Self {
        let value = serde_json::to_value(payload).unwrap_or_else(|_| json!({}));
        let rendered = bound_model_text(serde_json::to_string(&value).unwrap_or_default());
        Self { value, rendered }
    }
}

impl ToolOutput for BoundedJsonOutput {
    fn log_output(&self) -> String {
        self.rendered.clone()
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        FunctionToolOutput::from_text(self.rendered.clone(), Some(true))
            .to_response_item(call_id, payload)
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        CodeModeToolResult::from(self.value.clone())
    }
}

pub(crate) struct ShakeAgentHandler;

impl ToolExecutor<ToolInvocation> for ShakeAgentHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(SHAKE_AGENT_TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: self.tool_name().name,
            description: "Request or preview surgical context Shake on an owned loaded open descendant agent at its next safe reduction boundary without interrupting its active assignment. Returns synchronously with an accepted receipt (or read-only preview when `preview: true`); completion arrives as a correlated queue-only inter-agent message.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                BTreeMap::from([
                    (
                        "target".into(),
                        JsonSchema::string(Some(
                            "Target loaded open descendant agent path (for example \"worker\" or \"/root/worker/sub\") or thread id."
                                .into(),
                        )),
                    ),
                    (
                        "mode".into(),
                        JsonSchema::string_enum(
                            vec![json!("elide"), json!("images"), json!("thinking")],
                            Some("Shake mode (defaults to \"elide\").".into()),
                        ),
                    ),
                    (
                        "preview".into(),
                        JsonSchema::boolean(Some(
                            "When true, measure on a copy without writing artifacts or mutating history, returning a fingerprint for optional confirmation."
                                .into(),
                        )),
                    ),
                    (
                        "expected_fingerprint".into(),
                        JsonSchema::string(Some(
                            "Optional preview fingerprint checked at execution time; mismatched history returns stale without modifying context."
                                .into(),
                        )),
                    ),
                ]),
                Some(vec!["target".into()]),
                Some(false.into()),
            ),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
        Box::pin(async move {
            let arguments = function_arguments(&invocation.payload, SHAKE_AGENT_TOOL_NAME)?;
            let args: ShakeAgentArgs = parse_bounded_arguments(arguments)?;
            let mode = match args.mode.as_deref() {
                None => ShakeMode::Elide,
                Some(raw) => ShakeMode::parse(raw).ok_or_else(|| {
                    bounded_model_error("mode must be one of: elide, images, thinking")
                })?,
            };
            let preview = args.preview.unwrap_or(false);
            if preview && args.expected_fingerprint.is_some() {
                return Err(bounded_model_error(
                    "Cannot combine `preview: true` with `expected_fingerprint`.",
                ));
            }
            let target_id = resolve_descendant_target(&invocation, &args.target).await?;
            if preview {
                let readback = invocation
                    .session
                    .services
                    .agent_control
                    .preview_child_shake(
                        invocation.session.thread_id,
                        AgentTarget::Id(target_id),
                        mode,
                    )
                    .await
                    .map_err(bounded_controller_error)?;
                let payload = ShakePreviewPayload {
                    target: readback.agent_path.to_string(),
                    operation: "shake",
                    mode: mode.as_str(),
                    preview: true,
                    fingerprint: readback.preview.fingerprint,
                    tokens_before: readback.preview.tokens_before,
                    tokens_after: readback.preview.tokens_after,
                    tool_outputs: readback.preview.tool_outputs,
                    text_blocks: readback.preview.text_blocks,
                    images: readback.preview.images,
                    thinking_blocks: readback.preview.thinking_blocks,
                    unavailable_reason: readback.preview.unavailable_reason,
                };
                return Ok(boxed_tool_output(BoundedJsonOutput::from_serializable(
                    &payload,
                )));
            }
            let receipt = invocation
                .session
                .services
                .agent_control
                .request_child_maintenance(
                    invocation.session.thread_id,
                    AgentTarget::Id(target_id),
                    ExplicitMaintenanceOp::Shake {
                        mode,
                        expected_fingerprint: args.expected_fingerprint,
                    },
                    Some(invocation.call_id),
                )
                .await
                .map_err(bounded_controller_error)?;
            let payload = MaintenanceAcceptedPayload {
                request_id: receipt.request_id,
                target: receipt.agent_path.to_string(),
                operation: "shake",
                mode: Some(mode.as_str()),
                accepted: true,
                state: receipt.acceptance,
                note: MAINTENANCE_COMPLETION_NOTE,
            };
            Ok(boxed_tool_output(BoundedJsonOutput::from_serializable(
                &payload,
            )))
        })
    }
}

impl CoreToolRuntime for ShakeAgentHandler {}

pub(crate) struct CompactAgentHandler;

impl ToolExecutor<ToolInvocation> for CompactAgentHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(COMPACT_AGENT_TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: self.tool_name().name,
            description: "Request explicit context compaction on an owned loaded open descendant agent at its next safe reduction boundary without interrupting its active assignment. Returns synchronously with an accepted receipt; completion arrives as a correlated queue-only inter-agent message.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                BTreeMap::from([(
                    "target".into(),
                    JsonSchema::string(Some(
                        "Target loaded open descendant agent path (for example \"worker\" or \"/root/worker/sub\") or thread id."
                            .into(),
                    )),
                )]),
                Some(vec!["target".into()]),
                Some(false.into()),
            ),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
        Box::pin(async move {
            let arguments = function_arguments(&invocation.payload, COMPACT_AGENT_TOOL_NAME)?;
            let args: CompactAgentArgs = parse_bounded_arguments(arguments)?;
            let target_id = resolve_descendant_target(&invocation, &args.target).await?;
            let receipt = invocation
                .session
                .services
                .agent_control
                .request_child_maintenance(
                    invocation.session.thread_id,
                    AgentTarget::Id(target_id),
                    ExplicitMaintenanceOp::Compact,
                    Some(invocation.call_id),
                )
                .await
                .map_err(bounded_controller_error)?;
            let payload = MaintenanceAcceptedPayload {
                request_id: receipt.request_id,
                target: receipt.agent_path.to_string(),
                operation: "compact",
                mode: None,
                accepted: true,
                state: receipt.acceptance,
                note: MAINTENANCE_COMPLETION_NOTE,
            };
            Ok(boxed_tool_output(BoundedJsonOutput::from_serializable(
                &payload,
            )))
        })
    }
}

impl CoreToolRuntime for CompactAgentHandler {}

fn function_arguments<'a>(
    payload: &'a ToolPayload,
    tool_name: &str,
) -> Result<&'a str, FunctionCallError> {
    match payload {
        ToolPayload::Function { arguments } => Ok(arguments.as_str()),
        _ => Err(bounded_model_error(format!(
            "{tool_name} handler received unsupported payload"
        ))),
    }
}

fn parse_bounded_arguments<T: serde::de::DeserializeOwned>(
    arguments: &str,
) -> Result<T, FunctionCallError> {
    serde_json::from_str(arguments).map_err(|err| {
        bounded_model_error(format!("failed to parse maintenance tool arguments: {err}"))
    })
}

fn bounded_model_error(message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::RespondToModel(bound_model_text(message.into()))
}

fn bound_function_call_error(err: FunctionCallError) -> FunctionCallError {
    match err {
        FunctionCallError::RespondToModel(message) => bounded_model_error(message),
        other => other,
    }
}

fn bounded_controller_error(err: CodexErr) -> FunctionCallError {
    match err.details() {
        CodexErrorDetails::UnsupportedOperation(message)
        | CodexErrorDetails::InvalidRequest(message) => bounded_model_error(message.clone()),
        CodexErrorDetails::ThreadNotFound(id) => {
            bounded_model_error(format!("target `{id}` is not an owned open descendant"))
        }
        CodexErrorDetails::InternalAgentDied => {
            bounded_model_error("target agent is closed".to_string())
        }
        _ => bounded_model_error(format!("context maintenance request failed: {err}")),
    }
}

async fn resolve_descendant_target(
    invocation: &ToolInvocation,
    target: &str,
) -> Result<ThreadId, FunctionCallError> {
    if target.trim().is_empty() {
        return Err(bounded_model_error(
            "target must be a non-empty agent path or thread id.",
        ));
    }
    if ThreadId::from_string(target).is_err() {
        let source = &invocation.step_context.turn.session_source;
        let caller_path = source
            .get_agent_path()
            .or_else(|| (!source.is_non_root_agent()).then(AgentPath::root));
        match caller_path {
            Some(caller_path) => {
                if let Ok(resolved_path) = caller_path.resolve(target) {
                    if resolved_path == caller_path {
                        return Err(bounded_model_error(
                            "Context maintenance tools target an owned descendant agent, not the calling thread.",
                        ));
                    }
                    if !caller_path.is_ancestor_of(&resolved_path) {
                        return Err(bounded_model_error(format!(
                            "target `{resolved_path}` is not an owned open descendant of `{caller_path}`"
                        )));
                    }
                }
            }
            None => {
                return Err(bounded_model_error(format!(
                    "target `{target}` is not an owned open descendant"
                )));
            }
        }
    }
    resolve_agent_target(&invocation.session, &invocation.step_context.turn, target)
        .await
        .map_err(bound_function_call_error)
}

#[cfg(test)]
#[path = "context_maintenance_tests.rs"]
mod tests;
