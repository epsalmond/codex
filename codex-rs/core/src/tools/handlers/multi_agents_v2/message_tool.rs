//! Shared argument parsing and dispatch for native V2 and V3 agent messages.

use super::analytics::ToolCallAnalytics;
use super::*;
use crate::TurnStartOptions;
use crate::agent::api::AgentInput;
use crate::agent::api::AgentTarget;
use crate::agent::api::SendRequest;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::helper_daybreak::turn::explicit_program_for_agent;
use crate::agent::types::MessageDeliveryMode;
use crate::tools::context::FunctionToolOutput;
use codex_protocol::AgentPath;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `send_message` tool.
pub(crate) struct SendMessageArgs {
    pub(crate) target: String,
    pub(crate) message: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `followup_task` tool.
pub(crate) struct FollowupTaskArgs {
    pub(crate) target: String,
    pub(crate) message: String,
}

pub(super) fn message_content(message: String) -> Result<String, FunctionCallError> {
    if message.trim().is_empty() {
        return Err(FunctionCallError::RespondToModel(
            "Empty message can't be sent to an agent".to_string(),
        ));
    }
    Ok(message)
}

/// Handles the shared MultiAgentV2 message flow for both `send_message` and `followup_task`.
pub(super) async fn handle_message_string_tool(
    invocation: ToolInvocation,
    mode: MessageDeliveryMode,
    target: String,
    message: String,
    analytics: &mut ToolCallAnalytics,
) -> Result<FunctionToolOutput, FunctionCallError> {
    let message = message_content(message)?;
    let ToolInvocation {
        session,
        step_context,
        call_id,
        source,
        ..
    } = invocation;
    let turn = step_context.turn.clone();
    let receiver_thread_id = resolve_agent_target(&session, &turn, &target).await?;
    analytics.set_receiver(receiver_thread_id);
    let resume_config =
        build_agent_resume_config(&turn).map_err(FunctionCallError::RespondToModel)?;
    let receipt = session
        .services
        .agent_control
        .send(SendRequest {
            caller: session.thread_id,
            target: AgentTarget::Id(receiver_thread_id),
            resume_config,
            input: AgentInput::Message {
                message: agent_message_from_tool(message, &source),
                mode,
                source_response_id: step_context.source_response_id.get().cloned(),
                source_tool_call_id: session
                    .services
                    .rollout_thread_trace
                    .is_enabled()
                    .then(|| call_id.clone()),
            },
            start_options: TurnStartOptions {
                parent_turn_id: (mode != MessageDeliveryMode::QueueOnly)
                    .then(|| turn.sub_id.clone()),
                root_turn_id: turn.turn_metadata_state.root_turn_id(),
                turn_trigger: turn.turn_metadata_state.current_turn_trigger(),
                cyber_access_program: explicit_program_for_agent(&turn),
                ..Default::default()
            },
        })
        .await
        .map_err(|err| collab_v2_agent_error(receiver_thread_id, err))?;
    let receiver_agent_path = receipt.metadata.agent_path.ok_or_else(|| {
        FunctionCallError::RespondToModel("target agent is missing an agent_path".to_string())
    })?;
    let sender_can_wake = turn.config.multi_agent_v2.sibling_wake
        || turn
            .session_source
            .get_agent_path()
            .unwrap_or_else(AgentPath::root)
            .is_ancestor_of(&receiver_agent_path);
    let acceptance = match mode {
        MessageDeliveryMode::QueueOnly | MessageDeliveryMode::WakeWorker
            if receiver_agent_path.is_root() =>
        {
            "Message accepted into the root agent's queue. This acceptance does not confirm a new turn started; the root reads queued mail while active or on its next turn."
        }
        MessageDeliveryMode::QueueOnly if !sender_can_wake => {
            "Message accepted into the agent's queue. Only its ancestors can start a turn in it, so it reads this while active or on its next turn."
        }
        MessageDeliveryMode::QueueOnly => {
            "Message accepted into the agent's queue. This acceptance does not confirm a new turn started; use followup_task to request work from an idle agent."
        }
        MessageDeliveryMode::WakeWorker => {
            "Message accepted; an idle worker starts a new turn in its existing conversation. This acceptance does not confirm startup or completion."
        }
        MessageDeliveryMode::TriggerTurn => {
            "Follow-up accepted for turn processing; this does not confirm startup or completion."
        }
    };
    emit_sub_agent_activity(
        &session,
        &turn,
        SubAgentActivityItem {
            model: None,
            reasoning_effort: None,
            id: call_id.into(),
            agent_thread_id: receiver_thread_id,
            agent_path: receiver_agent_path,
            kind: SubAgentActivityKind::Interacted,
        },
    )
    .await;

    Ok(FunctionToolOutput::from_text(
        acceptance.to_string(),
        Some(true),
    ))
}
