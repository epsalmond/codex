//! `get_context_composition`: bounded, side-effect-free on-demand context inspection for
//! self or an owned direct/transitive open descendant.
//!
//! A fork-owned top-level tool: the server rejects new tools in the reserved `collaboration`
//! namespace. Caller identity is derived strictly from the trusted tool invocation session,
//! never from tool input arguments.

use super::*;
use crate::agent::control::AuthorizedRelationship;
use crate::agent::control::AuthorizedTarget;
use crate::context_manager::composition::build_unloaded_snapshot;
use crate::tools::handlers::multi_agents_spec::GET_CONTEXT_COMPOSITION_TOOL_NAME;
use crate::tools::handlers::multi_agents_spec::create_get_context_composition_tool;
use codex_protocol::AgentPath;
use codex_protocol::protocol::ShakeMode;
use codex_tools::ToolSpec;

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(GET_CONTEXT_COMPOSITION_TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        create_get_context_composition_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move { self.handle_call(invocation).await })
    }
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetContextCompositionArgs {
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    include_prospective_shake: bool,
    #[serde(default)]
    shake_mode: Option<ShakeMode>,
}

impl Handler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            payload,
            ..
        } = invocation;
        let turn = step_context.turn.clone();
        let arguments = function_arguments(payload)?;
        let args: GetContextCompositionArgs = parse_arguments(&arguments)?;

        let prospective_shake_mode = if args.include_prospective_shake {
            Some(args.shake_mode.unwrap_or(ShakeMode::Elide))
        } else if args.shake_mode.is_some() {
            return Err(FunctionCallError::RespondToModel(
                "shake_mode requires include_prospective_shake=true".to_string(),
            ));
        } else {
            None
        };

        let caller_name = || {
            turn.session_source
                .get_agent_path()
                .unwrap_or_else(AgentPath::root)
                .to_string()
        };

        let snapshot = match args.target {
            None => {
                // Self-inspection derives authority directly from the trusted invocation session.
                // If a thread manager is attached and maps this thread id to a different runtime,
                // refuse rather than inspecting across runtimes.
                if let Ok(state) = session.services.local_agent_runtime.upgrade()
                    && let Ok(loaded) = state.get_thread(session.thread_id).await
                    && !session
                        .services
                        .local_agent_runtime
                        .is_same_runtime(&loaded)
                {
                    return Err(FunctionCallError::RespondToModel(
                        "caller thread is not owned by this agent runtime".to_string(),
                    ));
                }
                session
                    .inspect_context_composition(caller_name(), prospective_shake_mode)
                    .await
            }
            Some(raw_target) => {
                if raw_target.trim().is_empty() {
                    return Err(FunctionCallError::RespondToModel(
                        "target must not be empty".to_string(),
                    ));
                }
                let target_thread_id = resolve_agent_target(&session, &turn, &raw_target).await?;
                if target_thread_id == session.thread_id
                    && session.services.local_agent_runtime.upgrade().is_err()
                {
                    session
                        .inspect_context_composition(caller_name(), prospective_shake_mode)
                        .await
                } else {
                    let authorized = session
                        .services
                        .local_agent_runtime
                        .authorize_self_or_descendant(session.thread_id, target_thread_id)
                        .await
                        .map_err(|err| collab_v2_agent_error(target_thread_id, err))?;
                    match authorized {
                        AuthorizedTarget::Loaded {
                            relationship,
                            thread,
                            metadata,
                        } => {
                            let agent_name = metadata
                                .and_then(|meta| meta.agent_path)
                                .map(|path| path.to_string())
                                .or_else(|| {
                                    (relationship == AuthorizedRelationship::SelfThread)
                                        .then(caller_name)
                                })
                                .unwrap_or_else(|| target_thread_id.to_string());
                            thread
                                .session
                                .inspect_context_composition(agent_name, prospective_shake_mode)
                                .await
                        }
                        AuthorizedTarget::Unloaded {
                            relationship,
                            metadata,
                        } => {
                            let agent_name = metadata
                                .agent_path
                                .map(|path| path.to_string())
                                .or_else(|| {
                                    (relationship == AuthorizedRelationship::SelfThread)
                                        .then(caller_name)
                                })
                                .unwrap_or_else(|| target_thread_id.to_string());
                            build_unloaded_snapshot(agent_name, chrono::Utc::now().timestamp())
                        }
                    }
                }
            }
        };

        Ok(agent_tool_output(
            GET_CONTEXT_COMPOSITION_TOOL_NAME,
            snapshot,
        ))
    }
}

#[cfg(test)]
#[path = "context_composition_tests.rs"]
mod tests;
