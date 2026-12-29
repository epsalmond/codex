//! Applies external interruption and stop requests to a registered agent without loading its runtime.
//!
//! An evicted worker is already idle. V3 reports a dead worker as an error.

use super::LocalAgentControl;
use crate::agent::api::AgentInfo;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use uuid::Uuid;

impl LocalAgentControl {
    /// Interrupts a spawned agent's current task, preserving the status observed before dispatch.
    pub(crate) async fn interrupt_spawned_agent(
        &self,
        caller: ThreadId,
        target: ThreadId,
        version: MultiAgentVersion,
    ) -> CodexResult<AgentInfo> {
        let receiver_agent = self.runtime.ensure_agent_known(target)?;
        if receiver_agent
            .agent_path
            .as_ref()
            .is_some_and(AgentPath::is_root)
        {
            return Err(CodexErr::UnsupportedOperation(
                "root is not a spawned agent".to_string(),
            ));
        }
        if target == caller {
            return Err(CodexErr::UnsupportedOperation(
                "an agent cannot interrupt itself; return your result and let the parent interrupt you if needed"
                    .to_string(),
            ));
        }
        receiver_agent.agent_path.as_ref().ok_or_else(|| {
            CodexErr::UnsupportedOperation("target agent is missing an agent_path".to_string())
        })?;
        let snapshot = self.inspect_agent(target).await?;
        let result = if version == MultiAgentVersion::V3 {
            self.stop_spawned_worker(target).await
        } else {
            self.interrupt_agent(target, Op::InterruptAgent)
                .await
                .map(drop)
        };
        match result {
            Ok(()) => {}
            Err(err)
                if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_))
                    || (version == MultiAgentVersion::V2
                        && matches!(err.details(), CodexErrorDetails::InternalAgentDied)) =>
            {
                if self.runtime.wake_mode_enabled()
                    && let Some(child_agent_path) = receiver_agent.agent_path
                {
                    self.interrupt_evicted_or_dead_wake_assignment(target, child_agent_path);
                }
            }
            Err(err) => return Err(err),
        }
        Ok(snapshot)
    }

    fn interrupt_evicted_or_dead_wake_assignment(
        &self,
        target: ThreadId,
        child_agent_path: AgentPath,
    ) {
        let turn_id = Uuid::now_v7().to_string();
        if let Some(assignment) = self
            .runtime
            .interrupt_idle_wake_assignment(target, &turn_id)
            && !self.runtime.publish_interrupted_assignment(
                &assignment,
                &turn_id,
                child_agent_path,
                /*note*/ None,
            )
        {
            tracing::warn!("failed to report interrupted agent {target} to its parent");
            self.runtime.wake_coordinator.cancel_assignment(&assignment);
        }
    }

    async fn stop_spawned_worker(&self, target: ThreadId) -> CodexResult<()> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(target).await?;
        // Pin the registered worker through acknowledgement and dead-thread cleanup.
        // If eviction won, pinning returns ThreadNotFound and the worker is already idle.
        let _resident = self.runtime.pin_v2_residency(&thread).await?;
        let result = thread.stop_worker().await;
        self.handle_thread_request_result(&thread, &state, result)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::control::AssignmentPhase;
    use crate::agent::control::TurnEndDisposition;
    use pretty_assertions::assert_eq;

    #[test]
    fn failed_interrupted_publish_cancels_assignment_instead_of_leaving_child_stuck() {
        let control = LocalAgentControl::default();
        control.runtime.enable_wake_mode();
        let coordinator = &control.runtime.wake_coordinator;
        let root_id = ThreadId::new();
        let child_id = ThreadId::new();
        let root_assignment = coordinator
            .begin_or_continue_assignment(
                root_id,
                None,
                "root-turn",
                /*allow_new_generation*/ true,
            )
            .expect("root assignment starts");
        let child_assignment = coordinator
            .reserve_child_assignment(root_assignment.clone(), child_id)
            .expect("child assignment admitted")
            .commit()
            .expect("child assignment commits");
        coordinator
            .begin_or_continue_assignment(
                child_id,
                Some(root_assignment.clone()),
                "child-turn",
                /*allow_new_generation*/ false,
            )
            .expect("child turn starts");
        assert_eq!(
            coordinator.classify_turn_end(
                &root_assignment,
                "root-turn",
                TurnEndDisposition::Succeeded,
            ),
            Ok(AssignmentPhase::Waiting)
        );

        // `AgentPath::root()` has no parent path, so `publish_interrupted_assignment` fails
        // before calling `publish_terminal_report`. The fallback must cancel the assignment
        // so the child is not left stuck in `Interrupted` with no report.
        control.interrupt_evicted_or_dead_wake_assignment(child_id, AgentPath::root());

        assert_eq!(coordinator.current_assignment(child_id), None);
        assert_eq!(coordinator.assignment_status(child_id), None);
        assert!(
            control
                .runtime
                .claim_next_report_for_delivery(&root_assignment)
                .is_none()
        );
        let _ = child_assignment;
    }
}
