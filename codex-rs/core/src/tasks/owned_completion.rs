//! Automatic completion wakes carry no user input or new assignment authority.

use crate::agent::control::AgentAssignmentId;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;

pub(super) enum PendingWorkCause {
    Mailbox,
    /// Durable injected agent mail is already in history; the turn samples it from there.
    RecordedMail,
    OwnedCompletion(Option<AgentAssignmentId>),
}

impl Session {
    pub(super) fn bind_owned_completion(
        &self,
        turn: &TurnContext,
        assignment: Option<&AgentAssignmentId>,
    ) -> CodexResult<()> {
        let Some(assignment) = assignment else {
            return self.bind_wake_assignment(turn, /*allow_new_generation*/ false);
        };
        self.services
            .local_agent_runtime
            .continue_owned_completion(assignment, &turn.sub_id)
            .map_err(|error| CodexErr::InvalidRequest(error.to_owned()))?;
        turn.agent_assignment.set(assignment.clone()).map_err(|_| {
            CodexErr::InvalidRequest("completion turn already has an assignment".to_owned())
        })
    }

    pub(super) async fn ready_owned_completion(&self) -> Option<PendingWorkCause> {
        let runtime = &self.services.local_agent_runtime;
        let assignment = runtime.current_wake_assignment(self.thread_id());
        if assignment.is_none() && self.session_source().await.is_non_root_agent() {
            return None;
        }
        if assignment
            .as_ref()
            .is_some_and(|id| !runtime.is_current_waiting_assignment(id))
        {
            return None;
        }
        let ready = assignment.as_ref().map_or_else(
            || {
                self.services
                    .async_completions
                    .has_ready(self.thread_id(), None)
            },
            |assignment| runtime.has_ready_owned_completions(assignment),
        );
        ready.then_some(PendingWorkCause::OwnedCompletion(assignment))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::control::AssignmentPhase;
    use crate::agent::control::TurnEndDisposition;
    use crate::agent::control::WorkKind;
    use crate::session::tests::make_session_and_context;
    use crate::tasks::PendingWorkStartResult;
    use codex_protocol::AgentPath;
    use codex_protocol::protocol::InterAgentCommunication;
    use pretty_assertions::assert_eq;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn shutdown_rejects_finite_hint_without_payload_and_preserves_pending_work() {
        let (session, turn) = make_session_and_context().await;
        let session = Arc::new(session);
        let runtime = &session.services.local_agent_runtime;
        runtime.enable_wake_mode();
        let assignment = runtime
            .begin_wake_assignment_for_turn(
                session.thread_id(),
                &turn.session_source,
                &turn.sub_id,
                true,
            )
            .unwrap()
            .unwrap();
        turn.agent_assignment.set(assignment.clone()).unwrap();
        let work = runtime
            .reserve_owned_work(&session, &turn, "tty", WorkKind::Task, None)
            .unwrap();
        work.mark_started();
        work.mark_yielded(false);
        assert_eq!(
            runtime
                .classify_wake_turn_end(&assignment, &turn.sub_id, TurnEndDisposition::Succeeded)
                .await,
            Ok(AssignmentPhase::Waiting)
        );
        // Close admission before releasing the producer, as runtime teardown can release cells
        // after shutdown's one task-abort pass. The terminal hint has no completion-store payload.
        session.close_task_admission_for_test().await;
        work.mark_terminal();
        drop(work);
        assert!(!session.services.async_completions.has_owned_work());
        assert!(
            matches!(session.ready_owned_completion().await, Some(PendingWorkCause::OwnedCompletion(Some(ref ready))) if ready == &assignment)
        );
        let communication = InterAgentCommunication::new(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            Vec::new(),
            "queued mail survives rejected completion wake".to_string(),
            false,
        );
        session
            .input_queue
            .enqueue_mailbox_communication(communication.clone().into(), Default::default())
            .await;
        assert_eq!(
            timeout(
                Duration::from_secs(5),
                session.maybe_start_turn_for_pending_work()
            )
            .await
            .expect("rejected completion wake must finish"),
            PendingWorkStartResult::Stale
        );
        assert!(session.active_turn.lock().await.is_none());
        assert!(runtime.has_ready_owned_completions(&assignment));
        assert!(runtime.is_current_waiting_assignment(&assignment));
        assert_eq!(
            session.input_queue.drain_mailbox_input_items().await.0,
            vec![crate::session::TurnInput::InterAgentCommunication(
                communication.into()
            )]
        );
    }

    #[tokio::test]
    async fn finite_hint_without_payload_passes_selector_and_bind_and_survives_paused_unstarted_turn()
     {
        let (session, turn) = make_session_and_context().await;
        let session = Arc::new(session);
        let runtime = &session.services.local_agent_runtime;
        runtime.enable_wake_mode();
        let assignment = runtime
            .begin_wake_assignment_for_turn(
                session.thread_id(),
                &turn.session_source,
                &turn.sub_id,
                true,
            )
            .unwrap()
            .unwrap();
        turn.agent_assignment.set(assignment.clone()).unwrap();
        let work = runtime
            .reserve_owned_work(&session, &turn, "tty", WorkKind::Task, None)
            .unwrap();
        work.mark_started();
        work.mark_yielded(false);
        assert_eq!(
            runtime
                .classify_wake_turn_end(&assignment, &turn.sub_id, TurnEndDisposition::Succeeded)
                .await,
            Ok(AssignmentPhase::Waiting)
        );
        work.mark_terminal();
        drop(work);
        assert!(!session.services.async_completions.has_owned_work());
        assert!(
            matches!(session.ready_owned_completion().await, Some(PendingWorkCause::OwnedCompletion(Some(ref ready))) if ready == &assignment)
        );
        session.input_queue.pause_wakeups();
        assert_eq!(
            session.maybe_start_turn_for_pending_work().await,
            PendingWorkStartResult::Stale
        );
        assert!(runtime.has_ready_owned_completions(&assignment));
        session.input_queue.resume_wakeups();
        let followup = session.new_default_turn().await;
        let rollback = session.guard_unstarted_turn_assignment(&followup.sub_id);
        session
            .bind_owned_completion(&followup, Some(&assignment))
            .unwrap();
        assert!(!runtime.has_ready_owned_completions(&assignment));
        drop(rollback);
        assert!(runtime.has_ready_owned_completions(&assignment));
        let next = session.new_default_turn().await;
        session
            .bind_owned_completion(&next, Some(&assignment))
            .unwrap();
        runtime.acknowledge_finite_terminal_hint(&assignment, &next.sub_id);
        assert_eq!(
            runtime
                .classify_wake_turn_end(&assignment, &next.sub_id, TurnEndDisposition::Succeeded)
                .await,
            Ok(AssignmentPhase::Completed)
        );
        assert!(session.ready_owned_completion().await.is_none());
    }

    #[tokio::test]
    async fn owned_completion_wake_inherits_previous_turn_start_options() {
        let (session, turn) = make_session_and_context().await;
        let session = Arc::new(session);
        let runtime = &session.services.local_agent_runtime;
        runtime.enable_wake_mode();
        let initiating_agent_path =
            AgentPath::try_from("/root/coordinator").expect("valid agent path");
        session
            .record_started_turn(
                &turn.sub_id,
                Some(codex_history::TurnAttribution {
                    turn_id: turn.sub_id.clone(),
                    client_turn_id: None,
                    turn_trigger: Some("delegation".to_string()),
                    parent_turn_id: Some("parent-turn-1".to_string()),
                    initiating_agent_path: Some(initiating_agent_path.clone()),
                    root_turn_id: Some("root-turn-1".to_string()),
                }),
            )
            .await;
        let assignment = runtime
            .begin_wake_assignment_for_turn(
                session.thread_id(),
                &turn.session_source,
                &turn.sub_id,
                /*allow_new_generation*/ true,
            )
            .unwrap()
            .unwrap();
        turn.agent_assignment.set(assignment.clone()).unwrap();
        let work = runtime
            .reserve_owned_work(&session, &turn, "tty", WorkKind::Task, None)
            .unwrap();
        work.mark_started();
        work.mark_yielded(false);
        assert_eq!(
            runtime
                .classify_wake_turn_end(&assignment, &turn.sub_id, TurnEndDisposition::Succeeded)
                .await,
            Ok(AssignmentPhase::Waiting)
        );
        work.mark_terminal();
        drop(work);

        assert_eq!(
            session.maybe_start_turn_for_pending_work().await,
            PendingWorkStartResult::Started
        );
        let metadata = {
            let active = session.active_turn.lock().await;
            let task = active
                .as_ref()
                .and_then(|active_turn| active_turn.task.as_ref())
                .expect("owned completion wake should install a running task");
            (
                task.turn_context.turn_metadata_state.parent_turn_id(),
                task.turn_context
                    .turn_metadata_state
                    .initiating_agent_path()
                    .cloned(),
                task.turn_context.turn_metadata_state.root_turn_id(),
                task.turn_context.turn_metadata_state.current_turn_trigger(),
            )
        };
        assert_eq!(
            metadata,
            (
                Some("parent-turn-1".to_string()),
                Some(initiating_agent_path),
                Some("root-turn-1".to_string()),
                Some("delegation".to_string()),
            )
        );
        session
            .abort_all_tasks(codex_protocol::protocol::TurnAbortReason::Interrupted)
            .await;
    }
}
