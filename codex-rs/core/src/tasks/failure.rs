//! Turn-scoped terminal failures requested by hosts after a turn has started.

use super::Session;
use super::TaskCancellation;
use crate::agent::control::TurnEndDisposition;
use crate::session::TurnInput;
use codex_extension_api::ThreadIdleCause;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnCompleteEvent;
use std::sync::Arc;

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "return mailbox injections before releasing active-turn ownership"
    )]
    pub(crate) async fn fail_turn_if_active(self: &Arc<Self>, turn_id: &str, error: ErrorEvent) {
        if !error.affects_turn_status() {
            return;
        }
        let (mut active_turn, returned_injections) = {
            let mut active = self.active_turn.lock().await;
            let Some(turn) = active.as_ref().filter(|turn| {
                turn.task
                    .as_ref()
                    .is_some_and(|task| task.turn_context.sub_id == turn_id)
            }) else {
                return;
            };
            let returned_injections = self
                .input_queue
                .requeue_unread_mail_with_injections(&turn.turn_state, /*pause*/ true)
                .await;
            let Some(active_turn) = active.take() else {
                return;
            };
            (active_turn, returned_injections)
        };
        let Some(mut task) = active_turn.task.take() else {
            return;
        };
        let context = Arc::clone(&task.turn_context);
        let _finalization = context.agent_assignment.get().and_then(|assignment| {
            self.services
                .local_agent_runtime
                .retain_assignment_finalization(assignment)
        });
        // Seal and capture the subtree before aborting work can detach descendants. A host-forced
        // failure always cascades: it can land while the task is still recording a child report,
        // so redelivering reports here (the transient path) could deliver one twice.
        let failure_work = context.agent_assignment.get().and_then(|assignment| {
            match self.services.local_agent_runtime.prepare_wake_turn_end(
                assignment,
                &context.sub_id,
                TurnEndDisposition::Errored,
                || self.input_queue.pause_wakeups(),
            ) {
                Ok(classification) => Some((assignment.clone(), classification)),
                Err(error) => {
                    tracing::warn!(%error, "failed to classify host turn failure");
                    None
                }
            }
        });
        if failure_work
            .as_ref()
            .is_some_and(|(_, classification)| classification.newly_classified)
        {
            self.emit_agent_wakeups_updated().await;
        }
        self.cancel_running_task(&mut task, &TaskCancellation::Failed, std::future::ready(()))
            .await;
        self.reject_realtime_handoffs_for_turn(&context.sub_id)
            .await;
        task.task
            .abort(Arc::clone(self), Arc::clone(&context))
            .await;
        // Accepted agent mail survives a host failure, held like a failed turn's until an explicit
        // follow-up or user turn. Other pending input is dropped.
        let mut pending: Vec<TurnInput> = self
            .input_queue
            .take_pending_input_for_turn_state(&active_turn.turn_state)
            .await
            .into_iter()
            .map(|entry| entry.input)
            .collect();
        let returned_pending_mail = pending
            .iter()
            .any(|item| matches!(item, TurnInput::InterAgentCommunication(_)));
        if returned_pending_mail {
            self.input_queue.pause_wakeups();
            self.input_queue.return_to_mailbox(&mut pending).await;
        }
        if returned_injections || returned_pending_mail {
            self.emit_agent_wakeups_updated().await;
        }
        self.send_event(&context, EventMsg::Error(error.clone()))
            .await;
        let started_at = context.turn_timing_state.started_at_unix_secs().await;
        let (completed_at, duration_ms, profile) = context
            .turn_timing_state
            .complete_profile_and_duration_ms()
            .await;
        self.services.analytics_events_client.track_turn_profile(
            codex_analytics::TurnProfileFact {
                turn_id: context.sub_id.clone(),
                profile,
            },
        );
        self.emit_turn_stop_lifecycle(context.extension_data.as_ref())
            .await;
        let event = EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: Some(context.root_turn_id()),
            turn_id: context.sub_id.clone(),
            last_agent_message: None,
            error: Some(error),
            started_at,
            completed_at,
            duration_ms,
            time_to_first_token_ms: context.turn_timing_state.time_to_first_token_ms().await,
            client_turn_id: context.client_turn_id.clone(),
        });
        if let Some((assignment, classification)) = failure_work {
            self.services
                .local_agent_runtime
                .finish_wake_turn_end(&assignment, classification)
                .await;
        }
        self.send_event(&context, event).await;
        self.services
            .local_agent_runtime
            .notify_active_turn_cleared();
        self.emit_thread_idle_lifecycle_if_idle(ThreadIdleCause::Failed)
            .await;
        if let Err(error) = self.flush_rollout().await {
            tracing::warn!(%error, "failed to flush terminal turn failure");
        }
    }
}

#[cfg(test)]
#[path = "failure_tests.rs"]
mod tests;
