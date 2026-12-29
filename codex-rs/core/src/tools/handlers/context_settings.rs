//! Bounded on-demand self context-settings read, update, and reset tools.
//!
//! Self identity is derived strictly from the trusted `ToolInvocation.session`.
//! Reads inspect existing captured policy and `context_usage_snapshot` without
//! preparing a request or refreshing observation timestamps. Writes commit
//! through the shared serialized thread-settings path and apply at the next
//! uncaptured request boundary without executing Shake or compaction.

use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_code_mode::CodeModeToolResult;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::context_settings::CompactionThreshold;
use codex_protocol::context_settings::ContextSettingsOverrides;
use codex_protocol::context_settings::ContextSettingsSnapshot;
use codex_protocol::context_settings::ContextSettingsUpdate;
use codex_protocol::context_settings::ShakeThreshold;
use codex_protocol::context_usage::AgentContextUsage;
use codex_protocol::models::ResponseInputItem;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolExecutorFuture;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_output_truncation::approx_token_count;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

pub(crate) const GET_CONTEXT_SETTINGS_TOOL_NAME: &str = "get_context_settings";
pub(crate) const UPDATE_CONTEXT_SETTINGS_TOOL_NAME: &str = "update_context_settings";

/// Maximum UTF-8 bytes allowed in model-facing tool outputs and errors.
pub(crate) const MAX_MODEL_OUTPUT_BYTES: usize = 4096;
/// Maximum approximate model tokens allowed in model-facing tool outputs and errors.
pub(crate) const MAX_MODEL_OUTPUT_TOKENS: usize = 768;
const MAX_IDENTIFIER_BYTES: usize = 128;

const APPLIES_AT_NEXT_UNCAPTURED_REQUEST: &str = "next_uncaptured_request";
const UPDATE_TIMING_NOTE: &str = "Applies to the next uncaptured request boundary; any already-captured request retains its settings.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetContextSettingsArgs {}

// Omission leaves a field untouched; explicit null is rejected as invalid.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

// Input-specific tagged enums reject unknown fields strictly without changing
// the persisted `codex_protocol::context_settings` rollout types. Empty struct
// variants are required because serde ignores extra fields on unit variants of
// internally tagged enums.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum ShakeThresholdArg {
    Off {},
    Percent { percent: i64 },
    Tokens { tokens: i64 },
}

impl From<ShakeThresholdArg> for ShakeThreshold {
    fn from(value: ShakeThresholdArg) -> Self {
        match value {
            ShakeThresholdArg::Off {} => Self::Off,
            ShakeThresholdArg::Percent { percent } => Self::Percent { percent },
            ShakeThresholdArg::Tokens { tokens } => Self::Tokens { tokens },
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum CompactionThresholdArg {
    ModelDefault {},
    Tokens { tokens: i64 },
}

impl From<CompactionThresholdArg> for CompactionThreshold {
    fn from(value: CompactionThresholdArg) -> Self {
        match value {
            CompactionThresholdArg::ModelDefault {} => Self::ModelDefault,
            CompactionThresholdArg::Tokens { tokens } => Self::Tokens { tokens },
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateContextSettingsArgs {
    #[serde(default, deserialize_with = "present")]
    reset: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    shake_threshold: Option<ShakeThresholdArg>,
    #[serde(default, deserialize_with = "present")]
    shake_cold_resume: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    shake_min_elidable_percent: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    shake_min_savings_tokens: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    compaction_threshold: Option<CompactionThresholdArg>,
    #[serde(default, deserialize_with = "present")]
    compaction_scope: Option<AutoCompactTokenLimitScope>,
    #[serde(default, deserialize_with = "present")]
    post_turn_compaction_percent: Option<u8>,
    #[serde(default, deserialize_with = "present")]
    child_reduction_enabled: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    child_reduction_threshold_tokens: Option<i64>,
}

impl UpdateContextSettingsArgs {
    fn into_update(self) -> Result<ContextSettingsUpdate, FunctionCallError> {
        let overrides = ContextSettingsOverrides {
            shake_threshold: self.shake_threshold.map(Into::into),
            shake_cold_resume: self.shake_cold_resume,
            shake_min_elidable_percent: self.shake_min_elidable_percent,
            shake_min_savings_tokens: self.shake_min_savings_tokens,
            compaction_threshold: self.compaction_threshold.map(Into::into),
            compaction_scope: self.compaction_scope,
            post_turn_compaction_percent: self.post_turn_compaction_percent,
            child_reduction_enabled: self.child_reduction_enabled,
            child_reduction_threshold_tokens: self.child_reduction_threshold_tokens,
        };
        let has_overrides = overrides != ContextSettingsOverrides::default();
        match (self.reset, has_overrides) {
            (Some(true), true) => Err(bounded_model_error(
                "Cannot combine `reset: true` with override fields.",
            )),
            (Some(true), false) => Ok(ContextSettingsUpdate::Reset),
            (Some(false) | None, true) => Ok(ContextSettingsUpdate::Patch { overrides }),
            (Some(false) | None, false) => Err(bounded_model_error(
                "Specify `reset: true` or at least one automatic context setting field to update.",
            )),
        }
    }
}

#[derive(Debug, Serialize)]
struct SnapshotStateView {
    published_revision: u64,
    captured_revision: Option<u64>,
    pending_next_request: bool,
}

#[derive(Debug, Serialize)]
struct ContextSettingsToolPayload {
    applies_at: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
    snapshot: SnapshotStateView,
    policy: codex_protocol::context_settings::ContextSettingsView,
    usage: Option<AgentContextUsage>,
}

struct BoundedContextSettingsOutput {
    value: Value,
    rendered: String,
}

impl BoundedContextSettingsOutput {
    fn new(
        mut snapshot: ContextSettingsSnapshot,
        mut usage: Option<AgentContextUsage>,
        note: Option<&'static str>,
    ) -> Self {
        truncate_utf8_in_place(&mut snapshot.policy.model, MAX_IDENTIFIER_BYTES);
        truncate_utf8_in_place(&mut snapshot.policy.model_provider_id, MAX_IDENTIFIER_BYTES);
        if let Some(usage) = &mut usage {
            // The sealed-item boundary and internal prepared floor are non-model metadata.
            usage.shake_watermark = None;
            usage.prepared_request_tokens = None;
            if let Some(model) = &mut usage.selected_model {
                truncate_utf8_in_place(model, MAX_IDENTIFIER_BYTES);
            }
        }
        let payload = ContextSettingsToolPayload {
            applies_at: APPLIES_AT_NEXT_UNCAPTURED_REQUEST,
            note,
            snapshot: SnapshotStateView {
                published_revision: snapshot.published_revision,
                captured_revision: snapshot.captured_revision,
                pending_next_request: snapshot.pending_next_request,
            },
            policy: snapshot.policy,
            usage,
        };
        let value = serde_json::to_value(&payload).unwrap_or_else(|_| {
            json!({
                "applies_at": APPLIES_AT_NEXT_UNCAPTURED_REQUEST,
                "snapshot": {
                    "published_revision": payload.snapshot.published_revision,
                    "captured_revision": payload.snapshot.captured_revision,
                    "pending_next_request": payload.snapshot.pending_next_request,
                }
            })
        });
        let rendered = bound_model_text(serde_json::to_string(&value).unwrap_or_default());
        Self { value, rendered }
    }
}

impl ToolOutput for BoundedContextSettingsOutput {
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

pub(crate) struct GetContextSettingsHandler;

impl ToolExecutor<ToolInvocation> for GetContextSettingsHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(GET_CONTEXT_SETTINGS_TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: self.tool_name().name,
            description: "Read this thread's current automatic context settings (auto-Shake, auto-compaction, post-turn compaction, and child reduction defaults), pending/applied revision state, and the most recent captured context usage snapshot without preparing a request or mutating observations.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::new(), /*required*/ None, Some(false.into())),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
        Box::pin(async move {
            let arguments =
                function_arguments(&invocation.payload, GET_CONTEXT_SETTINGS_TOOL_NAME)?;
            let _: GetContextSettingsArgs = parse_bounded_arguments(arguments)?;
            let captured_revision =
                Some(invocation.step_context.settings.context_settings_revision);
            let snapshot = invocation
                .session
                .context_settings_snapshot_for_step(captured_revision)
                .await;
            let usage = invocation.session.context_usage_snapshot().await;
            Ok(boxed_tool_output(BoundedContextSettingsOutput::new(
                snapshot, usage, /*note*/ None,
            )))
        })
    }
}

impl CoreToolRuntime for GetContextSettingsHandler {}

pub(crate) struct UpdateContextSettingsHandler;

impl ToolExecutor<ToolInvocation> for UpdateContextSettingsHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(UPDATE_CONTEXT_SETTINGS_TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: self.tool_name().name,
            description: "Update or reset this thread's automatic context settings (auto-Shake, auto-compaction, post-turn compaction, and child reduction defaults). Applies to thread defaults and the next uncaptured request boundary; already-captured requests retain their settings, and no Shake or compaction is executed by this call.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: update_context_settings_parameters_schema(),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
        Box::pin(async move {
            let arguments =
                function_arguments(&invocation.payload, UPDATE_CONTEXT_SETTINGS_TOOL_NAME)?;
            let args: UpdateContextSettingsArgs = parse_bounded_arguments(arguments)?;
            let update = args.into_update()?;
            let captured_revision =
                Some(invocation.step_context.settings.context_settings_revision);
            let snapshot = invocation
                .session
                .apply_self_context_settings_update(update, captured_revision)
                .await
                .map_err(|err| {
                    bounded_model_error(format!("invalid context settings update: {err}"))
                })?;
            let usage = invocation.session.context_usage_snapshot().await;
            Ok(boxed_tool_output(BoundedContextSettingsOutput::new(
                snapshot,
                usage,
                Some(UPDATE_TIMING_NOTE),
            )))
        })
    }
}

impl CoreToolRuntime for UpdateContextSettingsHandler {}

fn update_context_settings_parameters_schema() -> JsonSchema {
    let shake_threshold = JsonSchema::one_of(
        vec![
            JsonSchema::object(
                BTreeMap::from([(
                    "type".into(),
                    JsonSchema::string_enum(vec![json!("off")], Some("Disable auto-Shake.".into())),
                )]),
                Some(vec!["type".into()]),
                Some(false.into()),
            ),
            JsonSchema::object(
                BTreeMap::from([
                    (
                        "type".into(),
                        JsonSchema::string_enum(
                            vec![json!("percent")],
                            Some("Trigger auto-Shake at a percentage of the resolved context window.".into()),
                        ),
                    ),
                    (
                        "percent".into(),
                        JsonSchema::integer(Some("Integer 1..=100.".into())),
                    ),
                ]),
                Some(vec!["type".into(), "percent".into()]),
                Some(false.into()),
            ),
            JsonSchema::object(
                BTreeMap::from([
                    (
                        "type".into(),
                        JsonSchema::string_enum(
                            vec![json!("tokens")],
                            Some("Trigger auto-Shake at an absolute token count.".into()),
                        ),
                    ),
                    (
                        "tokens".into(),
                        JsonSchema::integer(Some("Positive integer token count.".into())),
                    ),
                ]),
                Some(vec!["type".into(), "tokens".into()]),
                Some(false.into()),
            ),
        ],
        Some(
            "Auto-Shake threshold override: {type:\"off\"}, {type:\"percent\", percent:1..=100}, or {type:\"tokens\", tokens:>=1}."
                .into(),
        ),
    );
    let compaction_threshold = JsonSchema::one_of(
        vec![
            JsonSchema::object(
                BTreeMap::from([(
                    "type".into(),
                    JsonSchema::string_enum(
                        vec![json!("modelDefault")],
                        Some("Use the captured model's catalog default compaction limit.".into()),
                    ),
                )]),
                Some(vec!["type".into()]),
                Some(false.into()),
            ),
            JsonSchema::object(
                BTreeMap::from([
                    (
                        "type".into(),
                        JsonSchema::string_enum(
                            vec![json!("tokens")],
                            Some("Set an explicit positive compaction token limit.".into()),
                        ),
                    ),
                    (
                        "tokens".into(),
                        JsonSchema::integer(Some("Positive integer token limit.".into())),
                    ),
                ]),
                Some(vec!["type".into(), "tokens".into()]),
                Some(false.into()),
            ),
        ],
        Some(
            "Automatic compaction threshold override: {type:\"modelDefault\"} or {type:\"tokens\", tokens:>=1}. Automatic compaction cannot be turned off."
                .into(),
        ),
    );
    let properties = BTreeMap::from([
        (
            "reset".into(),
            JsonSchema::boolean(Some(
                "Set true alone to clear this thread's overrides and restore its configured or inherited baseline.".into(),
            )),
        ),
        ("shake_threshold".into(), shake_threshold),
        (
            "shake_cold_resume".into(),
            JsonSchema::boolean(Some("Enable or disable the prompt-cache-expiry auto-Shake trigger.".into())),
        ),
        (
            "shake_min_elidable_percent".into(),
            JsonSchema::integer(Some(
                "Minimum percentage of measured context auto-Shake must free (0..=100).".into(),
            )),
        ),
        (
            "shake_min_savings_tokens".into(),
            JsonSchema::integer(Some(
                "Minimum tokens auto-Shake must free (non-negative integer).".into(),
            )),
        ),
        ("compaction_threshold".into(), compaction_threshold),
        (
            "compaction_scope".into(),
            JsonSchema::string_enum(
                vec![json!("total"), json!("body_after_prefix")],
                Some(
                    "Whether auto-compaction counts total active context (\"total\") or growth after the window prefix (\"body_after_prefix\")."
                        .into(),
                ),
            ),
        ),
        (
            "post_turn_compaction_percent".into(),
            JsonSchema::integer(Some(
                "Post-turn compaction threshold as 0..=100 percent of usable model window (0 disables)."
                    .into(),
            )),
        ),
        (
            "child_reduction_enabled".into(),
            JsonSchema::boolean(Some(
                "Enable or disable the child active-context reduction threshold (usable model-window admission still applies)."
                    .into(),
            )),
        ),
        (
            "child_reduction_threshold_tokens".into(),
            JsonSchema::integer(Some(
                "Positive token threshold for child reduction (descendant default on roots; active cap on children)."
                    .into(),
            )),
        ),
    ]);
    JsonSchema::object(properties, /*required*/ None, Some(false.into()))
}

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
        bounded_model_error(format!("failed to parse context settings arguments: {err}"))
    })
}

fn bounded_model_error(message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::RespondToModel(bound_model_text(message.into()))
}

pub(crate) fn bound_model_text(mut text: String) -> String {
    if text.len() <= MAX_MODEL_OUTPUT_BYTES && approx_token_count(&text) <= MAX_MODEL_OUTPUT_TOKENS
    {
        return text;
    }
    const SUFFIX: &str = "...[truncated]";
    let max_bytes = MAX_MODEL_OUTPUT_BYTES
        .min(MAX_MODEL_OUTPUT_TOKENS.saturating_mul(4))
        .saturating_sub(SUFFIX.len());
    truncate_utf8_in_place(&mut text, max_bytes);
    text.push_str(SUFFIX);
    while text.len() > MAX_MODEL_OUTPUT_BYTES || approx_token_count(&text) > MAX_MODEL_OUTPUT_TOKENS
    {
        text.truncate(text.len().saturating_sub(SUFFIX.len()));
        let next_len = text.len().saturating_sub(1);
        truncate_utf8_in_place(&mut text, next_len);
        text.push_str(SUFFIX);
    }
    text
}

fn truncate_utf8_in_place(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
}

#[cfg(test)]
#[path = "context_settings_tests.rs"]
mod tests;
