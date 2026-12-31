//! Safe-boundary explicit Shake/Compact maintenance for active and idle sessions.
//!
//! Manual child maintenance routes through the same request admission, inline
//! reduction, prompt/guard rebuild, and task-reservation machinery as automatic
//! reduction so active assignments, Code Mode workers, executed-tool state, MCP
//! bindings, and queued input are never interrupted or lost.

use std::sync::Arc;
use std::sync::Mutex as SyncMutex;

use codex_analytics::CompactionPhase;
use codex_async_utils::OrCancelExt;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ShakeMode;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::turn_input::TurnStartOptions;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::context_window::context_window_token_status_for_settings;
use super::handlers::ShakeTrigger;
use super::handlers::StandaloneCompaction;
use super::handlers::apply_shake;
use super::mid_turn_reduction::record_reduction;
use super::mid_turn_reduction::record_reduction_error;
use super::session::Session;
use super::step_context::StepContext;
use super::turn::run_inline_compact;
use super::turn_context::TurnContext;
use crate::agent::types::ContextReductionOutcome;
use crate::client::ModelClientSession;
use crate::compact_invocation::CompactionInvocation;
use crate::compact_remote_v2::CompactionFallback;
use crate::shake::ShakeFailure;
use crate::shake::ShakeOutcome;
use crate::shake::ShakeSkipReason;
use crate::state::ActiveTurn;
use crate::state::TaskKind;
use crate::state::TurnState;
use crate::tasks::SessionTask;
use crate::tasks::SessionTaskResult;
use crate::tasks::TaskStartOutcome;
use crate::tasks::TurnReservation;

const MAX_SUMMARY_BYTES: usize = 512;

/// Marker inserted on idle explicit-maintenance `TurnContext.extension_data`.
///
/// Prevents idle maintenance from draining queued mailbox input, blocking on
/// subagent execution-slot admission, or publishing a terminal child assignment
/// report on any outcome (success, error, or interruption).
pub(crate) struct ExplicitMaintenanceTurn;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplicitMaintenanceOp {
    Shake {
        mode: ShakeMode,
        expected_fingerprint: Option<String>,
    },
    Compact,
}

impl ExplicitMaintenanceOp {
    pub(crate) fn operation_name(&self) -> &'static str {
        match self {
            Self::Shake { .. } => "shake",
            Self::Compact => "compact",
        }
    }

    pub(crate) fn mode_name(&self) -> Option<&'static str> {
        match self {
            Self::Shake { mode, .. } => Some(mode.as_str()),
            Self::Compact => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplicitMaintenanceStatus {
    Applied,
    Noop,
    Skipped,
    Stale,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplicitMaintenanceAcceptance {
    /// Queued on an active turn and bound to that turn's safe reduction boundary.
    QueuedForActiveTurn,
    /// Admitted atomically on an idle session via a reserved maintenance task.
    AdmittedIdle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplicitMaintenanceReceipt {
    pub request_id: String,
    pub acceptance: ExplicitMaintenanceAcceptance,
}

/// Bounded correlated outcome for an explicit Shake/Compact request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExplicitMaintenanceResult {
    pub kind: &'static str,
    pub request_id: String,
    pub target: String,
    pub operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<&'static str>,
    pub status: ExplicitMaintenanceStatus,
    pub tokens_before: Option<i64>,
    /// Populated only when a trustworthy post-reduction measurement exists.
    pub tokens_after: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl ExplicitMaintenanceResult {
    pub(crate) fn new(
        request_id: String,
        target: String,
        op: &ExplicitMaintenanceOp,
        status: ExplicitMaintenanceStatus,
        tokens_before: Option<i64>,
        tokens_after: Option<i64>,
        summary: Option<String>,
    ) -> Self {
        let trusted_after = match status {
            ExplicitMaintenanceStatus::Applied | ExplicitMaintenanceStatus::Noop => tokens_after,
            ExplicitMaintenanceStatus::Skipped
            | ExplicitMaintenanceStatus::Stale
            | ExplicitMaintenanceStatus::Cancelled
            | ExplicitMaintenanceStatus::Failed => None,
        };
        Self {
            kind: "context_maintenance_result",
            request_id,
            target,
            operation: op.operation_name(),
            mode: op.mode_name(),
            status,
            tokens_before,
            tokens_after: trusted_after,
            summary: summary.map(truncate_summary),
        }
    }
}

/// Attribution needed to deliver a correlated completion back to a requesting parent.
#[derive(Clone, Debug)]
pub struct ExplicitMaintenanceParentTarget {
    pub parent_thread_id: ThreadId,
    pub parent_path: AgentPath,
    pub child_path: AgentPath,
    pub child_thread_id: ThreadId,
    pub source_tool_call_id: Option<codex_tool_call_id::ToolCallId>,
}

struct ExplicitMaintenanceDelivery {
    request_id: String,
    target_label: String,
    op: ExplicitMaintenanceOp,
    parent: Option<ExplicitMaintenanceParentTarget>,
    result_tx: Option<oneshot::Sender<ExplicitMaintenanceResult>>,
}

/// Once-cell delivery handle so every accepted request resolves at most once across
/// normal execution, rebuild failure, turn abort, and session shutdown.
#[derive(Clone)]
pub(crate) struct ExplicitMaintenanceHandle {
    inner: Arc<SyncMutex<Option<ExplicitMaintenanceDelivery>>>,
}

impl ExplicitMaintenanceHandle {
    fn new(
        request_id: String,
        target_label: String,
        op: ExplicitMaintenanceOp,
        parent: Option<ExplicitMaintenanceParentTarget>,
        result_tx: Option<oneshot::Sender<ExplicitMaintenanceResult>>,
    ) -> Self {
        Self {
            inner: Arc::new(SyncMutex::new(Some(ExplicitMaintenanceDelivery {
                request_id,
                target_label,
                op,
                parent,
                result_tx,
            }))),
        }
    }

    pub(crate) async fn finish(
        &self,
        sess: &Session,
        status: ExplicitMaintenanceStatus,
        tokens_before: Option<i64>,
        tokens_after: Option<i64>,
        summary: Option<String>,
        clear_in_flight: bool,
    ) {
        let delivery = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(delivery) = delivery else {
            return;
        };
        if clear_in_flight {
            sess.state.lock().await.explicit_maintenance_in_flight = false;
        }
        let result = ExplicitMaintenanceResult::new(
            delivery.request_id,
            delivery.target_label,
            &delivery.op,
            status,
            tokens_before,
            tokens_after,
            summary,
        );
        if let Some(tx) = delivery.result_tx {
            let _ = tx.send(result.clone());
        }
        if let Some(parent) = delivery.parent {
            sess.services
                .agent_control
                .deliver_maintenance_result(parent, result)
                .await;
        }
    }
}

pub(crate) struct PendingExplicitMaintenance {
    pub(crate) request_id: String,
    pub(crate) op: ExplicitMaintenanceOp,
    pub(crate) bound_turn_id: Option<String>,
    pub(crate) handle: ExplicitMaintenanceHandle,
}

/// Atomic handoff produced when a finishing turn clears `active_turn` while a
/// maintenance request bound to that turn is waiting.
pub(crate) struct IdleMaintenanceHandoff {
    pub(crate) request: PendingExplicitMaintenance,
    pub(crate) turn_state: Arc<Mutex<TurnState>>,
}

pub(crate) fn is_safe_explicit_maintenance_source(source: &SessionSource) -> bool {
    matches!(
        source,
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
    )
}

pub(crate) fn shake_outcome_status_and_summary(
    mode: ShakeMode,
    outcome: &ShakeOutcome,
) -> (ExplicitMaintenanceStatus, String) {
    match outcome {
        ShakeOutcome::Applied(result) => (
            ExplicitMaintenanceStatus::Applied,
            result.summary_line(mode),
        ),
        ShakeOutcome::Noop => (
            ExplicitMaintenanceStatus::Noop,
            "Nothing to shake.".to_string(),
        ),
        ShakeOutcome::Skipped(ShakeSkipReason::EphemeralThread) => (
            ExplicitMaintenanceStatus::Skipped,
            "Elide skipped for ephemeral thread; persistent threads are required for artifact recovery."
                .to_string(),
        ),
        ShakeOutcome::Stale => (
            ExplicitMaintenanceStatus::Stale,
            "History changed since the preview; no changes were applied.".to_string(),
        ),
        ShakeOutcome::Failed(ShakeFailure::InvalidSeal) => (
            ExplicitMaintenanceStatus::Failed,
            "Stored history seal is invalid; history was left unchanged.".to_string(),
        ),
        ShakeOutcome::Failed(ShakeFailure::ReplacementRefused) => (
            ExplicitMaintenanceStatus::Failed,
            "History changed while validating the sealed prefix; no changes were applied."
                .to_string(),
        ),
        ShakeOutcome::Failed(ShakeFailure::ArtifactRecovery) => (
            ExplicitMaintenanceStatus::Failed,
            "Artifact recovery could not be saved; no content was reduced.".to_string(),
        ),
    }
}

fn truncate_summary(mut text: String) -> String {
    if text.len() <= MAX_SUMMARY_BYTES {
        return text;
    }
    let mut end = MAX_SUMMARY_BYTES.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("...");
    text
}

impl Session {
    pub(crate) async fn uses_safe_explicit_maintenance(&self) -> bool {
        let source = self.session_source().await;
        is_safe_explicit_maintenance_source(&source)
    }

    /// Admits an explicit Shake or Compact request through safe reduction boundaries.
    ///
    /// - When idle, atomically reserves `active_turn` and installs an isolated
    ///   `ExplicitMaintenanceTask` without calling `spawn_task` or draining mailbox mail.
    /// - When active, queues at most one request bound to the active turn's ID so it runs
    ///   at the next safe boundary (or hands off atomically if the turn is already finishing)
    ///   without interrupting the ongoing assignment.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "explicit maintenance admission must atomically inspect active_turn, shutdown, and pending_explicit_maintenance"
    )]
    pub(crate) async fn request_explicit_maintenance(
        self: &Arc<Self>,
        request_id: String,
        op: ExplicitMaintenanceOp,
        parent: Option<ExplicitMaintenanceParentTarget>,
        result_tx: Option<oneshot::Sender<ExplicitMaintenanceResult>>,
    ) -> CodexResult<ExplicitMaintenanceReceipt> {
        let target_label = if let Some(parent) = &parent {
            parent.child_path.to_string()
        } else {
            self.session_source()
                .await
                .get_agent_path()
                .map(|path| path.to_string())
                .unwrap_or_else(|| self.thread_id.to_string())
        };

        let idle_reservation = {
            let mut active_turn = self.active_turn.lock().await;
            if self.is_shutting_down().await
                || matches!(*self.agent_status.borrow(), AgentStatus::Shutdown)
            {
                return Err(CodexErr::UnsupportedOperation(
                    "Target agent is closed or shutting down.".to_string(),
                ));
            }
            let mut state = self.state.lock().await;
            if state.pending_explicit_maintenance.is_some() || state.explicit_maintenance_in_flight
            {
                return Err(CodexErr::InvalidRequest(
                    "A context maintenance request is already pending or in progress for this agent."
                        .to_string(),
                ));
            }
            if matches!(op, ExplicitMaintenanceOp::Compact) && !self.enabled(Feature::TokenBudget) {
                let configuration = &state.session_configuration;
                configuration
                    .validate(&configuration.environments)
                    .map_err(|error| {
                        CodexErr::InvalidRequest(format!("Cannot start compaction. {error}"))
                    })?;
            }

            let handle = ExplicitMaintenanceHandle::new(
                request_id.clone(),
                target_label,
                op.clone(),
                parent,
                result_tx,
            );

            match active_turn.as_ref() {
                None => {
                    if self.turn_starts_closed() {
                        return Err(CodexErr::UnsupportedOperation(
                            "Target agent is closed or shutting down.".to_string(),
                        ));
                    }
                    state.explicit_maintenance_in_flight = true;
                    let reserved = active_turn.insert(ActiveTurn {
                        reserved_turn_id: Some(request_id.clone()),
                        ..ActiveTurn::default()
                    });
                    Some((
                        PendingExplicitMaintenance {
                            request_id: request_id.clone(),
                            op,
                            bound_turn_id: None,
                            handle,
                        },
                        Arc::clone(&reserved.turn_state),
                    ))
                }
                Some(active) => {
                    if active
                        .task
                        .as_ref()
                        .is_some_and(|task| task.kind == TaskKind::Compact)
                    {
                        return Err(CodexErr::InvalidRequest(
                            "Compaction is already running for this agent.".to_string(),
                        ));
                    }
                    let bound_turn_id = active
                        .task
                        .as_ref()
                        .map(|task| task.turn_context.sub_id.clone())
                        .or_else(|| active.turn_id.clone())
                        .or_else(|| active.reserved_turn_id.clone());
                    let Some(bound_turn_id) = bound_turn_id else {
                        return Err(CodexErr::InvalidRequest(
                            "Target agent turn state is transitioning; retry context maintenance."
                                .to_string(),
                        ));
                    };
                    state.pending_explicit_maintenance = Some(PendingExplicitMaintenance {
                        request_id: request_id.clone(),
                        op,
                        bound_turn_id: Some(bound_turn_id),
                        handle,
                    });
                    None
                }
            }
        };

        if let Some((request, turn_state)) = idle_reservation {
            self.launch_reserved_idle_maintenance(request, turn_state)
                .await;
            Ok(ExplicitMaintenanceReceipt {
                request_id,
                acceptance: ExplicitMaintenanceAcceptance::AdmittedIdle,
            })
        } else {
            Ok(ExplicitMaintenanceReceipt {
                request_id,
                acceptance: ExplicitMaintenanceAcceptance::QueuedForActiveTurn,
            })
        }
    }

    /// Claims a pending explicit maintenance request bound to `turn_id` and marks
    /// `explicit_maintenance_in_flight = true`. Cancels any stale request bound to a
    /// different turn so maintenance never silently targets another assignment.
    pub(crate) async fn claim_pending_explicit_maintenance_for_turn(
        &self,
        turn_id: &str,
    ) -> Option<PendingExplicitMaintenance> {
        let stale = {
            let mut state = self.state.lock().await;
            let pending = state.pending_explicit_maintenance.as_ref()?;
            if pending.bound_turn_id.as_deref() == Some(turn_id) {
                let claimed = state.pending_explicit_maintenance.take();
                state.explicit_maintenance_in_flight = true;
                return claimed;
            }
            state.pending_explicit_maintenance.take()
        };
        if let Some(stale) = stale {
            stale
                .handle
                .finish(
                    self,
                    ExplicitMaintenanceStatus::Cancelled,
                    /*tokens_before*/ None,
                    /*tokens_after*/ None,
                    Some("Original turn ended before maintenance ran.".to_string()),
                    /*clear_in_flight*/ false,
                )
                .await;
        }
        None
    }

    /// Runs any pending explicit maintenance request bound to `step_context.turn` at
    /// the final-response / no-follow-up safe boundary inside `run_turn`.
    pub(crate) async fn execute_explicit_maintenance_at_turn_end(
        self: &Arc<Self>,
        step_context: &Arc<StepContext>,
        client_session: &mut ModelClientSession,
        cancellation: &CancellationToken,
    ) {
        let Some(request) = self
            .claim_pending_explicit_maintenance_for_turn(&step_context.turn.sub_id)
            .await
        else {
            return;
        };
        let turn_context = &step_context.turn;
        let settings = turn_context.next_step_settings.load_full();
        let before = context_window_token_status_for_settings(
            self.as_ref(),
            turn_context.as_ref(),
            settings.as_ref(),
        )
        .await
        .active_context_tokens;

        if cancellation.is_cancelled() {
            let err = CodexErr::TurnAborted;
            record_reduction_error(self, before, &err).await;
            request
                .handle
                .finish(
                    self,
                    ExplicitMaintenanceStatus::Cancelled,
                    Some(before),
                    /*tokens_after*/ None,
                    Some("Turn was cancelled before maintenance ran.".to_string()),
                    /*clear_in_flight*/ true,
                )
                .await;
            return;
        }

        match request.op {
            ExplicitMaintenanceOp::Shake {
                mode,
                expected_fingerprint,
            } => {
                let outcome = apply_shake(
                    self,
                    turn_context.as_ref(),
                    mode,
                    expected_fingerprint,
                    ShakeTrigger::Manual,
                )
                .await;
                let (status, summary) = shake_outcome_status_and_summary(mode, &outcome);
                let after = match &outcome {
                    ShakeOutcome::Applied(_) => {
                        let after = context_window_token_status_for_settings(
                            self.as_ref(),
                            turn_context.as_ref(),
                            settings.as_ref(),
                        )
                        .await
                        .active_context_tokens;
                        record_reduction(self, ContextReductionOutcome::Shaken, before, after)
                            .await;
                        self.state.lock().await.insufficient_child_context = None;
                        Some(after)
                    }
                    ShakeOutcome::Noop => Some(before),
                    ShakeOutcome::Failed(_) => {
                        record_reduction_error(
                            self,
                            before,
                            &CodexErr::InvalidRequest(summary.clone()),
                        )
                        .await;
                        None
                    }
                    ShakeOutcome::Skipped(_) | ShakeOutcome::Stale => None,
                };
                request
                    .handle
                    .finish(
                        self,
                        status,
                        Some(before),
                        after,
                        Some(summary),
                        /*clear_in_flight*/ true,
                    )
                    .await;
            }
            ExplicitMaintenanceOp::Compact => {
                let replacement_step_context = if Arc::ptr_eq(&step_context.settings, &settings) {
                    Arc::clone(step_context)
                } else {
                    let mut replacement = (**step_context).clone();
                    replacement.settings = Arc::clone(&settings);
                    Arc::new(replacement)
                };
                let compact = run_inline_compact(
                    self,
                    Arc::clone(step_context),
                    replacement_step_context,
                    client_session,
                    CompactionInvocation::manual(CompactionPhase::PostTurn),
                    /*candidate*/ None,
                    CompactionFallback::Foreground,
                )
                .or_cancel(cancellation)
                .await
                .unwrap_or(Err(CodexErr::TurnAborted));
                match compact {
                    Ok(true) => {
                        let after = context_window_token_status_for_settings(
                            self.as_ref(),
                            turn_context.as_ref(),
                            settings.as_ref(),
                        )
                        .await
                        .active_context_tokens;
                        record_reduction(self, ContextReductionOutcome::Compacted, before, after)
                            .await;
                        self.state.lock().await.insufficient_child_context = None;
                        request
                            .handle
                            .finish(
                                self,
                                ExplicitMaintenanceStatus::Applied,
                                Some(before),
                                Some(after),
                                Some("Compacted context at turn end.".to_string()),
                                /*clear_in_flight*/ true,
                            )
                            .await;
                    }
                    Ok(false) => {
                        request
                            .handle
                            .finish(
                                self,
                                ExplicitMaintenanceStatus::Skipped,
                                Some(before),
                                /*tokens_after*/ None,
                                Some("Compaction was skipped for this thread.".to_string()),
                                /*clear_in_flight*/ true,
                            )
                            .await;
                    }
                    Err(err) => {
                        record_reduction_error(self, before, &err).await;
                        let status = if crate::tasks::ends_turn_as_interrupted(&err)
                            || cancellation.is_cancelled()
                        {
                            ExplicitMaintenanceStatus::Cancelled
                        } else {
                            ExplicitMaintenanceStatus::Failed
                        };
                        request
                            .handle
                            .finish(
                                self,
                                status,
                                Some(before),
                                /*tokens_after*/ None,
                                Some(format!("Compaction failed: {err}")),
                                /*clear_in_flight*/ true,
                            )
                            .await;
                    }
                }
            }
        }
    }

    /// Atomically clears a taskless finishing turn or hands its `active_turn` slot
    /// directly to an explicit maintenance request bound to `turn_context.sub_id`.
    ///
    /// Returns `(cleared_active_turn, optional_handoff)`. When a handoff is returned,
    /// `active_turn` already holds the reserved maintenance slot so no new assignment
    /// can interleave before maintenance runs.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "clearing the finishing turn and claiming its bound maintenance handoff must be atomic"
    )]
    pub(crate) async fn clear_taskless_turn_or_handoff_maintenance(
        &self,
        turn_context: &TurnContext,
        turn_state: &Arc<Mutex<TurnState>>,
        cancelled_or_closing: bool,
    ) -> (bool, Option<IdleMaintenanceHandoff>) {
        let mut cancelled_request = None;
        let mut handoff = None;
        let cleared = {
            let mut active_turn_guard = self.active_turn.lock().await;
            let matches_turn = active_turn_guard.as_ref().is_some_and(|active_turn| {
                active_turn.task.is_none() && Arc::ptr_eq(&active_turn.turn_state, turn_state)
            });
            if !matches_turn {
                false
            } else {
                let mut state = self.state.lock().await;
                let has_bound_request = state
                    .pending_explicit_maintenance
                    .as_ref()
                    .is_some_and(|req| req.bound_turn_id.as_deref() == Some(&turn_context.sub_id));
                if has_bound_request {
                    let req = state.pending_explicit_maintenance.take();
                    if let Some(req) = req {
                        let unavailable = cancelled_or_closing
                            || self.is_shutting_down().await
                            || self.turn_starts_closed()
                            || matches!(*self.agent_status.borrow(), AgentStatus::Shutdown);
                        if unavailable {
                            cancelled_request = Some(req);
                            *active_turn_guard = None;
                            true
                        } else {
                            state.explicit_maintenance_in_flight = true;
                            let reserved = active_turn_guard.insert(ActiveTurn {
                                reserved_turn_id: Some(req.request_id.clone()),
                                ..ActiveTurn::default()
                            });
                            handoff = Some(IdleMaintenanceHandoff {
                                request: req,
                                turn_state: Arc::clone(&reserved.turn_state),
                            });
                            false
                        }
                    } else {
                        *active_turn_guard = None;
                        true
                    }
                } else {
                    *active_turn_guard = None;
                    true
                }
            }
        };

        if let Some(req) = cancelled_request {
            req.handle
                .finish(
                    self,
                    ExplicitMaintenanceStatus::Cancelled,
                    /*tokens_before*/ None,
                    /*tokens_after*/ None,
                    Some("Target turn ended or closed before maintenance ran.".to_string()),
                    /*clear_in_flight*/ false,
                )
                .await;
        }
        (cleared, handoff)
    }

    pub(crate) fn launch_handed_off_idle_maintenance(
        self: &Arc<Self>,
        handoff: IdleMaintenanceHandoff,
    ) -> futures::future::BoxFuture<'static, ()> {
        let session = Arc::clone(self);
        Box::pin(async move {
            session
                .launch_reserved_idle_maintenance(handoff.request, handoff.turn_state)
                .await;
        })
    }

    pub(crate) async fn cancel_pending_explicit_maintenance_for_turn(
        &self,
        turn_id: &str,
        reason: &str,
    ) {
        let cancelled = {
            let mut state = self.state.lock().await;
            if state
                .pending_explicit_maintenance
                .as_ref()
                .is_some_and(|req| req.bound_turn_id.as_deref() == Some(turn_id))
            {
                state.pending_explicit_maintenance.take()
            } else {
                None
            }
        };
        if let Some(req) = cancelled {
            req.handle
                .finish(
                    self,
                    ExplicitMaintenanceStatus::Cancelled,
                    /*tokens_before*/ None,
                    /*tokens_after*/ None,
                    Some(reason.to_string()),
                    /*clear_in_flight*/ false,
                )
                .await;
        }
    }

    pub(crate) async fn cancel_pending_explicit_maintenance(&self, reason: &str) {
        let cancelled = self.state.lock().await.pending_explicit_maintenance.take();
        if let Some(req) = cancelled {
            req.handle
                .finish(
                    self,
                    ExplicitMaintenanceStatus::Cancelled,
                    /*tokens_before*/ None,
                    /*tokens_after*/ None,
                    Some(reason.to_string()),
                    /*clear_in_flight*/ false,
                )
                .await;
        }
    }

    async fn launch_reserved_idle_maintenance(
        self: &Arc<Self>,
        request: PendingExplicitMaintenance,
        turn_state: Arc<Mutex<TurnState>>,
    ) {
        let sub_id = request.request_id.clone();
        if self
            .register_root_turn_lifecycle_for_session(&sub_id)
            .await
            .is_err()
        {
            self.clear_taskless_turn(&turn_state).await;
            request
                .handle
                .finish(
                    self,
                    ExplicitMaintenanceStatus::Cancelled,
                    /*tokens_before*/ None,
                    /*tokens_after*/ None,
                    Some("Execution scope is shutting down.".to_string()),
                    /*clear_in_flight*/ true,
                )
                .await;
            return;
        }

        let turn_context = match &request.op {
            ExplicitMaintenanceOp::Shake { .. } => {
                self.new_turn_with_default_settings(sub_id.clone(), Default::default())
                    .await
            }
            ExplicitMaintenanceOp::Compact => {
                if self.enabled(Feature::TokenBudget) {
                    self.new_turn_with_default_settings(sub_id.clone(), Default::default())
                        .await
                } else {
                    match self
                        .new_turn_with_sub_id(
                            sub_id.clone(),
                            Default::default(),
                            Default::default(),
                        )
                        .await
                    {
                        Ok((turn_context, _)) => turn_context,
                        Err(err) => {
                            self.abandon_root_turn_lifecycle(&sub_id);
                            self.clear_taskless_turn(&turn_state).await;
                            request
                                .handle
                                .finish(
                                    self,
                                    ExplicitMaintenanceStatus::Failed,
                                    /*tokens_before*/ None,
                                    /*tokens_after*/ None,
                                    Some(format!("Cannot prepare compaction: {err}")),
                                    /*clear_in_flight*/ true,
                                )
                                .await;
                            return;
                        }
                    }
                }
            }
        };

        turn_context.extension_data.insert(StandaloneCompaction);
        turn_context.extension_data.insert(ExplicitMaintenanceTurn);

        let handle_for_fallback = request.handle.clone();
        let task = ExplicitMaintenanceTask {
            op: request.op,
            handle: request.handle,
        };
        let outcome = self
            .start_task(
                turn_context,
                Vec::new(),
                task,
                TurnReservation {
                    turn_state,
                    mail_start_options: TurnStartOptions::default(),
                    return_input_if_lost: false,
                },
            )
            .await;

        if !matches!(outcome, TaskStartOutcome::Started) {
            handle_for_fallback
                .finish(
                    self,
                    ExplicitMaintenanceStatus::Cancelled,
                    /*tokens_before*/ None,
                    /*tokens_after*/ None,
                    Some(
                        "Maintenance task could not start before the session state changed."
                            .to_string(),
                    ),
                    /*clear_in_flight*/ true,
                )
                .await;
        }
    }
}

struct ExplicitMaintenanceTask {
    op: ExplicitMaintenanceOp,
    handle: ExplicitMaintenanceHandle,
}

impl SessionTask for ExplicitMaintenanceTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Compact
    }

    fn span_name(&self) -> &'static str {
        "session_task.explicit_maintenance"
    }

    async fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        _input: Vec<super::TurnInput>,
        cancellation_token: CancellationToken,
    ) -> SessionTaskResult {
        let settings = ctx.next_step_settings.load_full();
        let before = context_window_token_status_for_settings(
            session.as_ref(),
            ctx.as_ref(),
            settings.as_ref(),
        )
        .await
        .active_context_tokens;

        if cancellation_token.is_cancelled() {
            let err = CodexErr::TurnAborted;
            record_reduction_error(&session, before, &err).await;
            self.handle
                .finish(
                    &session,
                    ExplicitMaintenanceStatus::Cancelled,
                    Some(before),
                    /*tokens_after*/ None,
                    Some("Maintenance cancelled before execution.".to_string()),
                    /*clear_in_flight*/ true,
                )
                .await;
            return Err(err);
        }

        match &self.op {
            ExplicitMaintenanceOp::Shake {
                mode,
                expected_fingerprint,
            } => {
                let outcome = apply_shake(
                    &session,
                    ctx.as_ref(),
                    *mode,
                    expected_fingerprint.clone(),
                    ShakeTrigger::Manual,
                )
                .await;
                let (status, summary) = shake_outcome_status_and_summary(*mode, &outcome);
                let after = match &outcome {
                    ShakeOutcome::Applied(_) => {
                        let after = context_window_token_status_for_settings(
                            session.as_ref(),
                            ctx.as_ref(),
                            settings.as_ref(),
                        )
                        .await
                        .active_context_tokens;
                        record_reduction(&session, ContextReductionOutcome::Shaken, before, after)
                            .await;
                        session.state.lock().await.insufficient_child_context = None;
                        Some(after)
                    }
                    ShakeOutcome::Noop => Some(before),
                    ShakeOutcome::Failed(_) => {
                        record_reduction_error(
                            &session,
                            before,
                            &CodexErr::InvalidRequest(summary.clone()),
                        )
                        .await;
                        None
                    }
                    ShakeOutcome::Skipped(_) | ShakeOutcome::Stale => None,
                };
                self.handle
                    .finish(
                        &session,
                        status,
                        Some(before),
                        after,
                        Some(summary),
                        /*clear_in_flight*/ true,
                    )
                    .await;
                Ok(None)
            }
            ExplicitMaintenanceOp::Compact => {
                if let Err(err) = session.check_rollout_budget() {
                    record_reduction_error(&session, before, &err).await;
                    self.handle
                        .finish(
                            &session,
                            ExplicitMaintenanceStatus::Failed,
                            Some(before),
                            /*tokens_after*/ None,
                            Some(format!("Compaction failed: {err}")),
                            /*clear_in_flight*/ true,
                        )
                        .await;
                    return Err(err);
                }
                let step_context = match session
                    .capture_step_context(Arc::clone(&ctx), &cancellation_token)
                    .await
                {
                    Ok(step_context) => step_context,
                    Err(err) => {
                        record_reduction_error(&session, before, &err).await;
                        let status = if crate::tasks::ends_turn_as_interrupted(&err)
                            || cancellation_token.is_cancelled()
                        {
                            ExplicitMaintenanceStatus::Cancelled
                        } else {
                            ExplicitMaintenanceStatus::Failed
                        };
                        self.handle
                            .finish(
                                &session,
                                status,
                                Some(before),
                                /*tokens_after*/ None,
                                Some(format!("Compaction failed: {err}")),
                                /*clear_in_flight*/ true,
                            )
                            .await;
                        return if crate::tasks::ends_turn_as_interrupted(&err) {
                            Err(err)
                        } else {
                            Ok(None)
                        };
                    }
                };
                let mut client_session = session.services.model_client.new_session();
                let compact = run_inline_compact(
                    &session,
                    Arc::clone(&step_context),
                    Arc::clone(&step_context),
                    &mut client_session,
                    CompactionInvocation::manual(CompactionPhase::StandaloneTurn),
                    /*candidate*/ None,
                    CompactionFallback::Foreground,
                )
                .or_cancel(&cancellation_token)
                .await
                .unwrap_or(Err(CodexErr::TurnAborted));
                match compact {
                    Ok(true) => {
                        let after = context_window_token_status_for_settings(
                            session.as_ref(),
                            ctx.as_ref(),
                            settings.as_ref(),
                        )
                        .await
                        .active_context_tokens;
                        record_reduction(
                            &session,
                            ContextReductionOutcome::Compacted,
                            before,
                            after,
                        )
                        .await;
                        session.state.lock().await.insufficient_child_context = None;
                        self.handle
                            .finish(
                                &session,
                                ExplicitMaintenanceStatus::Applied,
                                Some(before),
                                Some(after),
                                Some("Compacted context.".to_string()),
                                /*clear_in_flight*/ true,
                            )
                            .await;
                        Ok(None)
                    }
                    Ok(false) => {
                        self.handle
                            .finish(
                                &session,
                                ExplicitMaintenanceStatus::Skipped,
                                Some(before),
                                /*tokens_after*/ None,
                                Some("Compaction was skipped for this thread.".to_string()),
                                /*clear_in_flight*/ true,
                            )
                            .await;
                        Ok(None)
                    }
                    Err(err) => {
                        record_reduction_error(&session, before, &err).await;
                        let interrupted = crate::tasks::ends_turn_as_interrupted(&err)
                            || cancellation_token.is_cancelled();
                        let status = if interrupted {
                            ExplicitMaintenanceStatus::Cancelled
                        } else {
                            ExplicitMaintenanceStatus::Failed
                        };
                        self.handle
                            .finish(
                                &session,
                                status,
                                Some(before),
                                /*tokens_after*/ None,
                                Some(format!("Compaction failed: {err}")),
                                /*clear_in_flight*/ true,
                            )
                            .await;
                        if interrupted {
                            return Err(err);
                        }
                        let error = err.to_codex_protocol_error();
                        if error.is_usage_limit() {
                            session
                                .emit_turn_error_lifecycle(ctx.as_ref(), error, err.details())
                                .await;
                        }
                        Ok(None)
                    }
                }
            }
        }
    }

    async fn abort(&self, session: Arc<Session>, _ctx: Arc<TurnContext>) {
        self.handle
            .finish(
                &session,
                ExplicitMaintenanceStatus::Cancelled,
                /*tokens_before*/ None,
                /*tokens_after*/ None,
                Some("Maintenance task was aborted.".to_string()),
                /*clear_in_flight*/ true,
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::make_session_and_context;
    use pretty_assertions::assert_eq;

    #[tokio::test]
    async fn stale_duplicate_finish_cannot_clear_subsequent_in_flight_flag() {
        let (session, _) = make_session_and_context().await;
        let session = Arc::new(session);
        let (tx, rx) = oneshot::channel();
        let handle = ExplicitMaintenanceHandle::new(
            "req-1".to_string(),
            "/root/worker".to_string(),
            ExplicitMaintenanceOp::Compact,
            /*parent*/ None,
            Some(tx),
        );

        session.state.lock().await.explicit_maintenance_in_flight = true;
        handle
            .finish(
                &session,
                ExplicitMaintenanceStatus::Applied,
                Some(1000),
                Some(400),
                Some("done".to_string()),
                /*clear_in_flight*/ true,
            )
            .await;
        assert!(!session.state.lock().await.explicit_maintenance_in_flight);
        let first = rx.await.expect("first finish delivers result");
        assert_eq!(first.status, ExplicitMaintenanceStatus::Applied);

        // Simulate a newer maintenance request starting; a racing/stale finish on the
        // already-consumed handle must not clear the newer request's in_flight flag.
        session.state.lock().await.explicit_maintenance_in_flight = true;
        handle
            .finish(
                &session,
                ExplicitMaintenanceStatus::Cancelled,
                /*tokens_before*/ None,
                /*tokens_after*/ None,
                Some("stale".to_string()),
                /*clear_in_flight*/ true,
            )
            .await;
        assert!(
            session.state.lock().await.explicit_maintenance_in_flight,
            "stale duplicate finish must not clear a subsequent request's in_flight flag"
        );
    }

    #[tokio::test]
    async fn finalize_aborted_explicit_releases_in_flight_and_delivers_cancelled_result() {
        let (session, _) = make_session_and_context().await;
        let session = Arc::new(session);
        let (tx, rx) = oneshot::channel();
        let handle = ExplicitMaintenanceHandle::new(
            "req-abort".to_string(),
            "/root/worker".to_string(),
            ExplicitMaintenanceOp::Shake {
                mode: ShakeMode::Elide,
                expected_fingerprint: None,
            },
            /*parent*/ None,
            Some(tx),
        );

        session.state.lock().await.explicit_maintenance_in_flight = true;
        let mut admission =
            super::super::request_admission::ChildRequestAdmission::for_test_with_pending_explicit(
                handle,
                12_000,
                ContextReductionOutcome::Shaken,
                "shook".to_string(),
            );
        admission
            .finalize_aborted_explicit(&session, &CodexErr::TurnAborted)
            .await;

        assert!(!session.state.lock().await.explicit_maintenance_in_flight);
        let result = rx.await.expect("aborted rebuild delivers result");
        assert_eq!(result.status, ExplicitMaintenanceStatus::Cancelled);
        assert_eq!(result.tokens_before, Some(12_000));
        assert_eq!(result.tokens_after, None);
    }
}
