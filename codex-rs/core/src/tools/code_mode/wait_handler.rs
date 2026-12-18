use serde::Deserialize;

use crate::function_tool::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::ToolExposure;
use codex_code_mode::RuntimeResponse;
use codex_extension_api::CodeModeCellTiming;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use futures::future::BoxFuture;
use serde_json::Value;
use serde_json::json;

use super::CellWaitOutcome;
use super::DEFAULT_WAIT_YIELD_TIME_MS;
use super::ExecContext;
use super::TERMINATE_TOOL_NAME;
use super::WAIT_TOOL_NAME;
use super::handle_runtime_response;
use super::observation::code_mode_hook_tool_name;
use super::telemetry::CodeModeToolCallGuard;
use super::telemetry::trace_id;
use super::wait_spec::create_terminate_tool;
use super::wait_spec::create_wait_tool;

/// Refusal for `wait` calls in sessions where cell results are delivered automatically.
pub(crate) const RETIRED_WAIT_MESSAGE: &str =
    "results are delivered automatically; use `exec_terminate` to stop a cell";

pub struct CodeModeWaitHandler {
    spec: ToolSpec,
    mode: Mode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    /// Model-visible `wait`, which polls or terminates a cell.
    Wait,
    /// Model-visible `exec_terminate`; cell results are otherwise delivered automatically.
    TerminateOnly,
    /// Hidden `wait` that explains the replacement to models trained on it.
    Retired,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminateArgs {
    cell_id: String,
}

#[derive(Debug, Deserialize)]
struct ExecWaitArgs {
    cell_id: String,
    #[serde(default = "default_wait_yield_time_ms")]
    yield_time_ms: u64,
    #[serde(default)]
    max_tokens: Option<usize>,
    #[serde(default)]
    terminate: bool,
}

fn default_wait_yield_time_ms() -> u64 {
    DEFAULT_WAIT_YIELD_TIME_MS
}

fn parse_arguments<T>(arguments: &str) -> Result<T, FunctionCallError>
where
    T: for<'de> Deserialize<'de>,
{
    serde_json::from_str(arguments).map_err(|err| {
        FunctionCallError::RespondToModel(format!("failed to parse function arguments: {err}"))
    })
}

impl ToolExecutor<ToolInvocation> for CodeModeWaitHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(self.name())
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn exposure(&self) -> ToolExposure {
        match self.mode {
            Mode::Wait | Mode::TerminateOnly => ToolExposure::Direct,
            Mode::Retired => ToolExposure::Hidden,
        }
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl CodeModeWaitHandler {
    pub(crate) fn new(
        description_override: Option<&str>,
        parameters_override: Option<&str>,
    ) -> Self {
        Self {
            spec: create_wait_tool(description_override, parameters_override),
            mode: Mode::Wait,
        }
    }

    /// `exec_terminate`, registered instead of `wait` when cell results are delivered
    /// automatically.
    pub(crate) fn terminate_only() -> Self {
        Self {
            spec: create_terminate_tool(),
            mode: Mode::TerminateOnly,
        }
    }

    /// Hidden `wait` that refuses with a pointer to automatic delivery and `exec_terminate`.
    pub(crate) fn retired() -> Self {
        Self {
            spec: create_wait_tool(
                /*description_override*/ None, /*parameters_override*/ None,
            ),
            mode: Mode::Retired,
        }
    }

    fn name(&self) -> &'static str {
        match self.mode {
            Mode::Wait | Mode::Retired => WAIT_TOOL_NAME,
            Mode::TerminateOnly => TERMINATE_TOOL_NAME,
        }
    }

    /// Parses `(cell_id, terminate, yield_time_ms, max_tokens)` for the handler's mode.
    fn parse_call(
        &self,
        arguments: &str,
    ) -> Result<(String, bool, u64, Option<usize>), FunctionCallError> {
        match self.mode {
            Mode::Wait | Mode::Retired => {
                let args: ExecWaitArgs = parse_arguments(arguments)?;
                Ok((
                    args.cell_id,
                    args.terminate,
                    args.yield_time_ms,
                    args.max_tokens,
                ))
            }
            Mode::TerminateOnly => {
                let args: TerminateArgs = parse_arguments(arguments)?;
                Ok((
                    args.cell_id,
                    /*terminate*/ true,
                    DEFAULT_WAIT_YIELD_TIME_MS,
                    /*max_tokens*/ None,
                ))
            }
        }
    }

    // Default to interrupted if this future is dropped; telemetry::CodeModeToolCallGuard::finish
    // overwrites this handler's captured span on explicit success or failure, including early errors.
    #[tracing::instrument(
        name = "code_mode.handler.wait",
        level = "info",
        skip_all,
        fields(
            conversation.id = %invocation.session.thread_id,
            turn_id = invocation.step_context.turn.sub_id.as_str(),
            call_id = trace_id(&invocation.call_id),
            cell.id = tracing::field::Empty,
            outcome = "interrupted",
        )
    )]
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let handler_span = tracing::Span::current();
        let ToolInvocation {
            session,
            step_context,
            call_id,
            tool_name,
            payload,
            ..
        } = invocation;
        let turn = step_context.turn.clone();

        let mut telemetry = CodeModeToolCallGuard::new(
            &session,
            turn.sub_id.clone(),
            turn.turn_metadata_state.clone(),
            call_id.clone(),
            self.name(),
            handler_span,
        );
        let result = match payload {
            ToolPayload::Function { .. } if self.mode == Mode::Retired => Err(
                FunctionCallError::RespondToModel(RETIRED_WAIT_MESSAGE.to_string()),
            ),
            ToolPayload::Function { arguments }
                if tool_name.is_default_namespace() && tool_name.name.as_str() == self.name() =>
            {
                let (cell_id, terminate, yield_time_ms, max_tokens) =
                    self.parse_call(&arguments).inspect_err(|_error| {
                        telemetry.finish(/*success*/ false);
                    })?;
                let exec = ExecContext { session, turn };
                let started_at = std::time::Instant::now();
                telemetry.cell_id = Some(cell_id.clone());
                let cell_id_text = cell_id.clone();
                let cell_id = codex_code_mode::CellId::new(cell_id);
                let code_mode = &exec.session.services.code_mode_service;
                let yielded = code_mode.dispatch_broker.yielded_cell(&cell_id);
                // An authoritative collected identity also survives provider shutdown/restart.
                let wait_response = if terminate
                    && self.mode == Mode::Wait
                    && let Some(id) = exec
                        .session
                        .services
                        .async_completions
                        .collected_cell(cell_id.as_str())
                {
                    Ok(CellWaitOutcome::AlreadyCollected(id))
                } else if terminate {
                    exec.session
                        .services
                        .code_mode_service
                        .terminate(codex_code_mode::TerminateRequest {
                            cell_id: cell_id.clone(),
                            max_output_tokens: max_tokens,
                        })
                        .await
                        .map(CellWaitOutcome::Runtime)
                } else {
                    code_mode
                        .wait(
                            codex_code_mode::WaitRequest {
                                cell_id: cell_id.clone(),
                                yield_time_ms,
                                max_output_tokens: max_tokens,
                            },
                            step_context.preempt.clone(),
                            &exec.session.services.async_completions,
                        )
                        .await
                }
                .map_err(|error| {
                    telemetry.finish(/*success*/ false);
                    FunctionCallError::RespondToModel(error)
                })?;
                // A terminating wait and an interrupt racing a wait can also find a cell
                // after its terminal result was transferred to automatic completion.
                let wait_response = if self.mode != Mode::TerminateOnly
                    && matches!(
                        wait_response,
                        CellWaitOutcome::Runtime(codex_code_mode::WaitOutcome::MissingCell(_))
                    )
                    && let Some(id) = exec
                        .session
                        .services
                        .async_completions
                        .collected_cell(cell_id.as_str())
                {
                    CellWaitOutcome::AlreadyCollected(id)
                } else {
                    wait_response
                };
                let wait_response = match wait_response {
                    CellWaitOutcome::AlreadyCollected(id) => {
                        telemetry.record_cell_timing(&cell_id, CodeModeCellTiming::CellUnavailable);
                        exec.session.services.elicitations.wait_until_clear().await;
                        telemetry.finish(/*success*/ true);
                        return Ok(boxed_tool_output(
                            crate::tools::context::FunctionToolOutput::from_text(
                                format!(
                                    "Cell {cell_id_text} was already collected for automatic completion (message id: {id}). Delivery may still be pending; this wait does not consume or resend the result."
                                ),
                                Some(true),
                            ),
                        ));
                    }
                    CellWaitOutcome::Runtime(response) => response,
                };
                if self.mode == Mode::TerminateOnly
                    && let codex_code_mode::WaitOutcome::MissingCell(_) = &wait_response
                {
                    // The cell finished on its own; automatic delivery reports its result.
                    telemetry.finish(/*success*/ false);
                    return Err(FunctionCallError::RespondToModel(format!(
                        "cell {cell_id_text} already finished; its result was delivered automatically"
                    )));
                }
                if let codex_code_mode::WaitOutcome::LiveCell(response) = &wait_response {
                    // Dispatch already records failed waits. Re-parsing {"cell_id": 5} during
                    // replay used to abort the whole trace, and even a valid string can name
                    // a closed cell. Only the host can confirm which cell this wait reached.
                    let runtime_cell_id = match response {
                        RuntimeResponse::Yielded { cell_id, .. }
                        | RuntimeResponse::Terminated { cell_id, .. }
                        | RuntimeResponse::Result { cell_id, .. } => cell_id,
                    };
                    let cell_trace = exec
                        .session
                        .services
                        .rollout_thread_trace
                        .code_cell_trace_context(
                            exec.turn.sub_id.as_str(),
                            runtime_cell_id.as_str(),
                        );
                    cell_trace.record_wait_target(&call_id);
                    tracing::Span::current().record("cell.id", trace_id(runtime_cell_id.as_str()));
                    telemetry.cell_id = Some(runtime_cell_id.to_string());
                    exec.session
                        .services
                        .executed_tool_calls
                        .register_cell(runtime_cell_id, &call_id);
                    if !matches!(response, RuntimeResponse::Yielded { .. }) {
                        telemetry.record_cell_timing(
                            runtime_cell_id,
                            CodeModeCellTiming::WaitFinished {
                                result_buffered_for: wait_response
                                    .result_buffered_for()
                                    .unwrap_or_default(),
                            },
                        );
                        cell_trace.record_ended(response);
                        code_mode.finish_cell_dispatch(runtime_cell_id);
                        exec.session
                            .services
                            .analytics_events_client
                            .track_code_mode_tool_call(
                                codex_analytics::CodeModeToolCallFact::CellClosed {
                                    thread_id: exec.session.thread_id.to_string(),
                                    turn_id: exec.turn.sub_id.clone(),
                                    cell_id: runtime_cell_id.to_string(),
                                },
                            );
                    }
                } else {
                    telemetry.record_cell_timing(&cell_id, CodeModeCellTiming::CellUnavailable);
                }
                if let Some(cell) = yielded
                    && !matches!(
                        &wait_response,
                        codex_code_mode::WaitOutcome::LiveCell(RuntimeResponse::Yielded { .. })
                    )
                {
                    cell.collected
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if let Some(code_mode_host_duration) = wait_response.code_mode_host_duration() {
                    telemetry.record_code_mode_host_duration(code_mode_host_duration);
                }
                exec.session.services.elicitations.wait_until_clear().await;
                let wall_time = wait_response
                    .code_mode_host_duration()
                    .unwrap_or_else(|| started_at.elapsed());
                Ok(boxed_tool_output(handle_runtime_response(
                    &step_context.settings.model_info,
                    wait_response.into(),
                    max_tokens,
                    exec.session.services.code_mode_service.output_truncation(),
                    wall_time,
                    exec.turn.config.code_mode.experimental_show_cell_overhead,
                    exec.turn.code_mode_automatic_completion(),
                )))
            }
            _ => Err(FunctionCallError::RespondToModel(format!(
                "{} expects JSON arguments",
                self.name()
            ))),
        };
        telemetry.finish(
            result
                .as_ref()
                .is_ok_and(codex_tools::ToolOutput::success_for_logging),
        );
        result
    }
}

/// Bounded hook view of a Code Mode `wait` call; it mirrors the model's
/// arguments, all of which are identifiers, durations, or flags.
fn wait_observation_input(args: &ExecWaitArgs) -> Value {
    let mut input = json!({
        "cell_id": args.cell_id,
        "yield_time_ms": args.yield_time_ms,
        "terminate": args.terminate,
    });
    if let (Some(max_tokens), Value::Object(fields)) = (args.max_tokens, &mut input) {
        fields.insert("max_tokens".to_string(), json!(max_tokens));
    }
    input
}

impl CoreToolRuntime for CodeModeWaitHandler {
    fn pre_tool_use_payload(&self, _invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        // Code-mode `wait` is runtime control for an existing code cell, not a
        // standalone user action. Tool calls made from code mode still flow
        // through normal dispatch, but hooks should not block or rewrite the
        // wait loop itself; they observe it as an observational event.
        None
    }

    fn observational_hook_tool_name(&self, invocation: &ToolInvocation) -> Option<HookToolName> {
        Some(code_mode_hook_tool_name(invocation))
    }

    fn observational_hook_tool_input<'a>(
        &'a self,
        invocation: &'a ToolInvocation,
    ) -> BoxFuture<'a, Option<Value>> {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return None;
            };
            match self.mode {
                Mode::Wait | Mode::Retired => {
                    let args: ExecWaitArgs = parse_arguments(arguments).ok()?;
                    Some(wait_observation_input(&args))
                }
                Mode::TerminateOnly => {
                    let args: TerminateArgs = parse_arguments(arguments).ok()?;
                    Some(json!({ "cell_id": args.cell_id }))
                }
            }
        })
    }

    fn post_tool_use_payload(
        &self,
        _invocation: &ToolInvocation,
        _result: &dyn ToolOutput,
    ) -> Option<PostToolUsePayload> {
        // The wait result feeds code-mode control flow, so do not let
        // PostToolUse replace it with model-facing hook feedback.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::ExecWaitArgs;
    use super::parse_arguments;
    use super::wait_observation_input;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    #[test]
    fn wait_observation_input_uses_defaults_and_bounded_fields() {
        let args: ExecWaitArgs =
            parse_arguments(r#"{"cell_id":"3"}"#).expect("parse wait arguments");

        assert_eq!(
            wait_observation_input(&args),
            json!({
                "cell_id": "3",
                "yield_time_ms": super::DEFAULT_WAIT_YIELD_TIME_MS,
                "terminate": false,
            })
        );
    }

    #[test]
    fn wait_observation_input_keeps_terminate_and_token_limit() {
        let args: ExecWaitArgs = parse_arguments(
            r#"{"cell_id":"9","terminate":true,"max_tokens":50,"yield_time_ms":5}"#,
        )
        .expect("parse wait arguments");

        assert_eq!(
            wait_observation_input(&args),
            json!({
                "cell_id": "9",
                "yield_time_ms": 5,
                "terminate": true,
                "max_tokens": 50,
            })
        );
    }
}
