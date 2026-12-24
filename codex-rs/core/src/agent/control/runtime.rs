//! Shared state and startup bindings for one local agent tree.
//! Registry identity is allocation identity; cloning this handle preserves ownership checks.

use super::LocalAgentControl;
use super::coordinator::AgentAssignmentId;
use super::coordinator::AgentWakeCoordinator;
use super::coordinator::AssignmentPhase;
use super::coordinator::ClaimedTerminalReport;
use super::coordinator::NamedPendingWork;
use super::coordinator::TerminalReportDeliveryGuard;
use super::coordinator::TurnEndDisposition;
use super::dispatcher::WakeDispatcherLifetime;
use super::execution::AgentExecutionLimiter;
use super::residency::V2Residency;
use super::work_lifecycle::WorkAdmissionError;
use super::work_lifecycle::WorkCoordinator;
use super::work_lifecycle::WorkObservation;
use crate::agent::api::AgentControl;
use crate::agent::registry::AgentRegistry;
use crate::config::RolloutBudgetConfig;
use crate::rollout_budget::RolloutBudget;
use crate::session::time_reminder::TurnCost;
use crate::thread_manager::AgentTreeShutdownFailure;
use crate::thread_manager::AgentTreeShutdownFailureReason;
use crate::thread_manager::AgentTreeShutdownReport;
use crate::thread_manager::SuspendedAgentTree;
use crate::thread_manager::ThreadIdGenerator;
use crate::thread_manager::ThreadManagerState;
use arc_swap::ArcSwapOption;
use codex_extension_api::ThreadInstructionsProvider;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::AgentErrorContext;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_rollout_trace::ThreadTraceContext;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;
use uuid::Uuid;

// Avoid retaining an unbounded number of failures during a long-lived tree's lifetime.
const MAX_RETAINED_SHUTDOWN_FAILURES: usize = 64;

#[derive(Debug)]
pub(crate) struct AgentTreeShutdownState {
    members: TaskTracker,
    report: Mutex<AgentTreeShutdownReport>,
    disposition: OnceLock<TreeDisposition>,
    suspended: Mutex<SuspendedAgentTree>,
    children: Mutex<HashMap<ThreadId, TaskTracker>>,
}

#[derive(Debug)]
enum TreeDisposition {
    Shutdown,
    Suspend {
        root: ThreadId,
        evicted_writers: TaskTracker,
    },
}

impl Default for AgentTreeShutdownState {
    fn default() -> Self {
        Self {
            members: TaskTracker::new(),
            disposition: OnceLock::new(),
            suspended: Mutex::default(),
            children: Mutex::default(),
            report: Mutex::new(AgentTreeShutdownReport {
                tree_id: Uuid::now_v7(),
                failures: Vec::new(),
                omitted_failures: 0,
            }),
        }
    }
}

impl AgentTreeShutdownState {
    pub(crate) async fn wait(&self) -> CodexResult<()> {
        self.wait_detailed()
            .await
            .map_err(|_| CodexErr::Fatal("agent tree shutdown did not complete cleanly".to_owned()))
    }

    pub(crate) async fn wait_detailed(&self) -> Result<(), AgentTreeShutdownReport> {
        self.members.wait().await;
        // The source may need to reopen an evicted parent's writer after all live
        // sessions stop. Both shutdown waiters and suspension callers join that write.
        if let Some(TreeDisposition::Suspend {
            evicted_writers, ..
        }) = self.disposition.get()
        {
            evicted_writers.wait().await;
        }
        let report = self
            .report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if report.failures.is_empty() && report.omitted_failures == 0 {
            Ok(())
        } else {
            Err(report)
        }
    }

    pub(crate) async fn suspended_tree(&self) -> CodexResult<SuspendedAgentTree> {
        self.wait().await?;
        Ok(self
            .suspended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    fn record_failure(&self, failure: AgentTreeShutdownFailure) {
        let tree_id = {
            let mut report = self.report.lock().unwrap_or_else(PoisonError::into_inner);
            if report.failures.len() < MAX_RETAINED_SHUTDOWN_FAILURES {
                report.failures.push(failure.clone());
            } else {
                report.omitted_failures = report.omitted_failures.saturating_add(/*rhs*/ 1);
            }
            report.tree_id
        };
        let (reason, phase, error_kind) = match &failure.reason {
            AgentTreeShutdownFailureReason::OperationFailed { phase, error_kind } => {
                ("operation_failed", Some(*phase), Some(*error_kind))
            }
            AgentTreeShutdownFailureReason::GuardAbandoned => ("guard_abandoned", None, None),
        };
        let thread_id = failure.thread_id.map(tracing::field::display);
        tracing::warn!(
            %tree_id,
            operation = failure.operation,
            phase,
            thread_id,
            reason,
            error_kind,
            "agent tree shutdown failure recorded"
        );
    }
}

#[derive(Clone)]
pub(crate) struct AgentTreeMembership {
    state: Arc<AgentTreeShutdownState>,
    _member: TaskTrackerToken,
    _child: Option<TaskTrackerToken>,
}

impl AgentTreeMembership {
    pub(crate) fn into_teardown_guard(
        self,
        operation: &'static str,
        thread_id: Option<ThreadId>,
    ) -> AgentTreeTeardownGuard {
        AgentTreeTeardownGuard {
            membership: self,
            operation,
            thread_id,
            completed: false,
        }
    }
}

/// Marks tree shutdown as failed if teardown work exits without completing.
pub(crate) struct AgentTreeTeardownGuard {
    membership: AgentTreeMembership,
    operation: &'static str,
    thread_id: Option<ThreadId>,
    completed: bool,
}

impl AgentTreeTeardownGuard {
    pub(crate) fn clone_for_teardown(
        &self,
        operation: &'static str,
        thread_id: Option<ThreadId>,
    ) -> Self {
        self.membership
            .clone()
            .into_teardown_guard(operation, thread_id)
    }

    pub(crate) fn set_thread_id(&mut self, thread_id: ThreadId) {
        self.thread_id = Some(thread_id);
    }

    pub(crate) fn record_shutdown_failure(&self, phase: &'static str, error_kind: &'static str) {
        self.membership
            .state
            .record_failure(AgentTreeShutdownFailure::operation_failed(
                self.operation,
                phase,
                self.thread_id,
                error_kind,
            ));
    }

    pub(crate) fn complete(mut self) {
        self.completed = true;
    }
}

impl Drop for AgentTreeTeardownGuard {
    fn drop(&mut self) {
        if !self.completed {
            // Record before membership is dropped, so a waiter cannot snapshot first.
            self.membership
                .state
                .record_failure(AgentTreeShutdownFailure {
                    operation: self.operation,
                    thread_id: self.thread_id,
                    reason: AgentTreeShutdownFailureReason::GuardAbandoned,
                });
        }
    }
}

/// Local tree state, kept separate from the shared agent operation interface.
#[derive(Clone)]
pub(crate) struct LocalAgentRuntime {
    /// Weak handle back to the global thread registry/state.
    /// This is `Weak` to avoid reference cycles and shadow persistence of the form
    /// `ThreadManagerState -> CodexThread -> Session -> SessionServices -> ThreadManagerState`.
    pub(super) manager: Weak<ThreadManagerState>,
    /// Captured at construction so delegates retain their manager's allocation policy.
    pub(super) thread_id_generator: ThreadIdGenerator,
    pub(super) agent_execution_limiter: Arc<AgentExecutionLimiter>,
    /// Session-scoped state shared by the root thread and every cloned sub-agent control handle.
    pub(crate) rollout_budget: Arc<RolloutBudget>,
    /// Native V2 workers take a reference to the current root turn's balance at turn start.
    pub(crate) turn_cost: Arc<ArcSwapOption<TurnCost>>,
    /// The user-selected root routing tier, shared by the entire agent tree.
    pub(super) root_service_tier: Arc<ArcSwapOption<String>>,
    /// Retains the root's opt-in instruction provider even when the root is unloaded.
    pub(super) shared_thread_instructions_provider:
        Arc<OnceLock<Arc<dyn ThreadInstructionsProvider>>>,
    pub(super) registry: Arc<AgentRegistry>,
    pub(super) residency: Arc<V2Residency>,
    /// In-memory assignment obligations and terminal reports for the agent tree.
    pub(super) wake_coordinator: Arc<AgentWakeCoordinator>,
    pub(super) wake_dispatcher: Option<Arc<WakeDispatcherLifetime>>,
    wake_mode_enabled: Arc<AtomicBool>,
    root_waits_for_children: Arc<AtomicBool>,
    work_observation_enabled: Arc<AtomicBool>,
    /// Bounded work state shared by the root and its owned child tree.
    pub(super) work_lifecycle: Arc<WorkCoordinator>,
    pub(super) unconfirmed_results: Arc<AtomicUsize>,
    pub(super) mailboxes: Arc<super::mailbox::Mailboxes>,
    /// Shared by every session in this tree, including private delegates.
    pub(crate) shutdown: CancellationToken,
    shutdown_state: Arc<AgentTreeShutdownState>,
}

impl LocalAgentRuntime {
    pub(crate) fn claim_next_report_for_delivery(
        &self,
        parent: &AgentAssignmentId,
    ) -> Option<ClaimedTerminalReport> {
        self.wake_coordinator.claim_next_mailbox_report(parent)
    }

    /// Takes the oldest wake request off the queue, for tests that have no dispatcher.
    #[cfg(test)]
    pub(crate) fn claim_next_wake_assignment(&self) -> Option<AgentAssignmentId> {
        self.wake_coordinator
            .claim_next_wake_request()
            .and_then(|request| request.assignment().cloned())
    }

    pub(super) fn new(
        manager: Weak<ThreadManagerState>,
        thread_id_generator: ThreadIdGenerator,
        rollout_budget: Option<RolloutBudgetConfig>,
    ) -> Self {
        let wake_coordinator = Arc::new(AgentWakeCoordinator::default());
        let work_lifecycle = Arc::new(WorkCoordinator::new(Arc::clone(&wake_coordinator)));
        let runtime = Self {
            manager,
            thread_id_generator,
            registry: Arc::default(),
            residency: Arc::new(V2Residency::new(Arc::clone(&wake_coordinator))),
            wake_coordinator,
            wake_dispatcher: Some(Arc::new(WakeDispatcherLifetime::default())),
            wake_mode_enabled: Arc::new(AtomicBool::new(false)),
            root_waits_for_children: Arc::new(AtomicBool::new(false)),
            work_observation_enabled: Arc::new(AtomicBool::new(false)),
            work_lifecycle,
            unconfirmed_results: Arc::default(),
            mailboxes: Arc::default(),
            shutdown: CancellationToken::new(),
            shutdown_state: Arc::default(),
            agent_execution_limiter: Arc::default(),
            rollout_budget: Arc::default(),
            turn_cost: Arc::default(),
            root_service_tier: Arc::new(ArcSwapOption::from(None)),
            shared_thread_instructions_provider: Arc::default(),
        };
        if let Some(rollout_budget) = rollout_budget {
            runtime.rollout_budget.configure(rollout_budget);
        }
        runtime
    }

    pub(crate) async fn wait_for_children(&self, parent: ThreadId) {
        let children = self
            .shutdown_state
            .children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&parent)
            .cloned();
        if let Some(children) = children {
            children.close();
            children.wait().await;
        }
    }

    pub(crate) fn admit_session(
        &self,
        parent: Option<ThreadId>,
    ) -> CodexResult<AgentTreeMembership> {
        let mut children = self
            .shutdown_state
            .children
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut membership = self.admit_start()?;
        children.retain(|_, tracker| !tracker.is_empty());
        membership._child = parent.map(|id| children.entry(id).or_default().token());
        Ok(membership)
    }

    pub(crate) fn tree_id(&self) -> Uuid {
        self.shutdown_state
            .report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tree_id
    }

    /// Bind local startup to the same tree state with this session's identity.
    pub(crate) fn control(&self, session_id: SessionId) -> LocalAgentControl {
        LocalAgentControl {
            session_id,
            runtime: self.clone(),
        }
    }

    pub(crate) fn hold_finite_work(&self) -> Option<Arc<crate::thread_manager::FiniteWorkHold>> {
        let manager = self.manager.upgrade()?;
        Some(crate::thread_manager::FiniteWorkHold::new(
            &manager.finite_work_count,
        ))
    }

    pub(crate) fn work_observation(&self) -> WorkObservation {
        self.work_lifecycle.observation()
    }

    // Root turns are tracked only for an observed root, so an unobserved session keeps no
    // lifecycle state and can never reach the tracked-turn cap.
    pub(crate) fn root_turn_started(&self, turn_id: &str) -> Result<(), WorkAdmissionError> {
        if !self.work_observation_enabled() {
            return Ok(());
        }
        self.work_lifecycle.root_turn_started(turn_id)
    }

    pub(crate) fn root_turn_terminal(&self, turn_id: &str) {
        if self.work_observation_enabled() {
            self.work_lifecycle.root_turn_terminal(turn_id);
        }
    }

    pub(crate) fn root_turn_output_forwarded(&self, turn_id: &str) {
        if self.work_observation_enabled() {
            self.work_lifecycle.root_turn_output_forwarded(turn_id);
        }
    }

    pub(crate) fn root_turn_abandoned(&self, turn_id: &str) {
        if self.work_observation_enabled() {
            self.work_lifecycle.root_turn_abandoned(turn_id);
        }
    }
}

/// Local construction binds identity after reading history. Hosts and internal children
/// provide an already-bound controller without selecting a backend again.
#[derive(Clone)]
pub(crate) enum AgentControlInit {
    Local(LocalAgentControl),
    Provided {
        control: Arc<dyn AgentControl>,
        runtime: LocalAgentRuntime,
    },
}

impl From<LocalAgentControl> for AgentControlInit {
    fn from(control: LocalAgentControl) -> Self {
        Self::Local(control)
    }
}

impl AgentControlInit {
    pub(crate) fn runtime(&self) -> &LocalAgentRuntime {
        match self {
            Self::Local(control) => &control.runtime,
            Self::Provided { runtime, .. } => runtime,
        }
    }

    pub(crate) fn control(&self) -> &dyn AgentControl {
        match self {
            Self::Local(control) => control,
            Self::Provided { control, .. } => control.as_ref(),
        }
    }
}

impl LocalAgentRuntime {
    pub(crate) fn admit_start(&self) -> CodexResult<AgentTreeMembership> {
        if self.shutdown_state.members.is_closed() {
            return Err(
                CodexErr::InvalidRequest("agent runtime is shutting down".to_owned())
                    .with_agent_context(AgentErrorContext::RuntimeShutdown),
            );
        }
        let membership = AgentTreeMembership {
            state: Arc::clone(&self.shutdown_state),
            _member: self.shutdown_state.members.token(),
            _child: None,
        };
        // Closing a TaskTracker does not reject new tokens. Recheck so a start racing with
        // shutdown is either admitted before the fence or rejected after it.
        if self.shutdown_state.members.is_closed() {
            return Err(
                CodexErr::InvalidRequest("agent runtime is shutting down".to_owned())
                    .with_agent_context(AgentErrorContext::RuntimeShutdown),
            );
        }
        Ok(membership)
    }

    pub(crate) fn request_shutdown(&self) -> Arc<AgentTreeShutdownState> {
        let disposition = self
            .shutdown_state
            .disposition
            .get_or_init(|| TreeDisposition::Shutdown);
        self.shutdown_state.members.close();
        self.shutdown.cancel();
        if matches!(disposition, TreeDisposition::Shutdown) {
            self.mailboxes.close();
        }
        Arc::clone(&self.shutdown_state)
    }

    pub(crate) fn request_suspension(
        &self,
        root: ThreadId,
    ) -> CodexResult<Arc<AgentTreeShutdownState>> {
        let disposition = self.shutdown_state.disposition.get_or_init(|| {
            let evicted_writers = TaskTracker::new();
            let guard = AgentTreeMembership {
                state: Arc::clone(&self.shutdown_state),
                _member: evicted_writers.token(),
                _child: None,
            }
            .into_teardown_guard("save_evicted_parent_results", Some(root));
            evicted_writers.close();
            let runtime = self.clone();
            tokio::spawn(async move {
                if let Err(failure) = runtime.save_results_after_eviction().await {
                    runtime.record_shutdown_failure(failure);
                }
                runtime.mailboxes.close();
                guard.complete();
            });
            TreeDisposition::Suspend {
                root,
                evicted_writers,
            }
        });
        if !matches!(disposition, TreeDisposition::Suspend { root: owner, .. } if *owner == root) {
            return Err(CodexErr::InvalidRequest(
                "agent tree shutdown already has a different disposition".into(),
            ));
        }
        Ok(self.request_shutdown())
    }

    async fn save_results_after_eviction(&self) -> Result<(), AgentTreeShutdownFailure> {
        self.shutdown_state.members.wait().await;
        if self.unconfirmed_results.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        // A failed teardown may still own a writer. Never reopen it.
        if !self
            .shutdown_state
            .report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failures
            .is_empty()
        {
            return Ok(());
        }
        for parent in self
            .registry
            .live_agents()
            .into_iter()
            .filter_map(|agent| agent.agent_id)
        {
            let results = self
                .mailboxes
                .take(parent, crate::PendingAgentMessage::awaits_result_write);
            if results.is_empty() {
                continue;
            }
            let failed = |phase, kind| {
                AgentTreeShutdownFailure::operation_failed(
                    "save_evicted_parent_results",
                    phase,
                    Some(parent),
                    kind,
                )
            };
            let owner = self
                .registry
                .evicted_environments(parent)
                .ok_or_else(|| failed("locate_parent", "parent_not_evicted"))?;
            self.upgrade()
                .map_err(|_| failed("open_writer", "manager_unavailable"))?
                .save_evicted_parent_results(parent, &owner.config, owner.history_mode, &results)
                .await
                .map_err(|err| {
                    failed(
                        "persist",
                        crate::thread_manager::thread_store_error_kind(&err),
                    )
                })?;
        }
        // A task that claimed a result and stopped before its append returned leaves
        // an unconfirmed write. Only its writer knows whether the append took effect.
        if self.unconfirmed_results.load(Ordering::Acquire) != 0 {
            return Err(AgentTreeShutdownFailure::operation_failed(
                "tree_suspension",
                "persist_child_result",
                /*thread_id*/ None,
                "unconfirmed_write",
            ));
        }
        Ok(())
    }

    pub(crate) fn suspension_root(&self) -> Option<ThreadId> {
        match self.shutdown_state.disposition.get() {
            Some(TreeDisposition::Suspend { root, .. }) => Some(*root),
            _ => None,
        }
    }

    pub(crate) fn record_root_wake_after(&self, previous_turn_id: String) {
        self.shutdown_state
            .suspended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wake_root_after = Some(previous_turn_id);
    }

    pub(crate) fn record_suspended_turn(&self, thread_id: ThreadId, turn_id: String) {
        let mut tree = self
            .shutdown_state
            .suspended
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.suspension_root() == Some(thread_id) {
            tree.root_turn_id = Some(turn_id);
            tree.wake_root_after = None;
        } else {
            tree.child_turns.insert(thread_id, turn_id);
        }
    }

    /// The caller must hold tree membership until this record has been written. This keeps
    /// the completed shutdown report stable for every waiter.
    pub(crate) fn record_shutdown_failure(&self, failure: AgentTreeShutdownFailure) {
        self.shutdown_state.record_failure(failure);
    }

    pub(crate) fn generate_thread_id(&self) -> ThreadId {
        (self.thread_id_generator)()
    }

    pub(crate) fn notify_active_turn_cleared(&self) {
        self.wake_coordinator.notify_active_turn_cleared();
    }

    pub(crate) fn wake_mode_enabled(&self) -> bool {
        self.wake_mode_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn enable_wake_mode(&self) {
        self.wake_mode_enabled.store(true, Ordering::Release);
    }

    pub(crate) fn set_root_waits_for_children(&self, wait: bool) {
        self.root_waits_for_children.store(wait, Ordering::Release);
    }

    /// Returns the lifetime recorded when `thread_id` was spawned in this process.
    pub(crate) fn agent_lifetime(
        &self,
        thread_id: ThreadId,
    ) -> Option<codex_config::config_toml::AgentLifetime> {
        self.registry.agent_lifetime(thread_id)
    }

    pub(crate) fn root_waits_for_children(&self) -> bool {
        self.root_waits_for_children.load(Ordering::Acquire)
    }

    /// Enables observation for an Exec root that ends its turn while children work. Interactive
    /// roots are not observed yet.
    pub(crate) fn enable_work_observation(&self) {
        self.work_observation_enabled.store(true, Ordering::Release);
    }

    pub(crate) fn work_observation_enabled(&self) -> bool {
        self.wake_mode_enabled() && self.work_observation_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn terminal_report_is_current(
        &self,
        report_id: &ResponseItemId,
        thread_id: ThreadId,
    ) -> bool {
        self.wake_coordinator
            .report_is_current_for_thread(report_id, thread_id)
    }

    #[cfg(test)]
    pub(crate) fn acknowledge_terminal_report_mailbox_delivery(
        &self,
        report_id: &ResponseItemId,
        thread_id: ThreadId,
    ) -> bool {
        self.wake_coordinator
            .acknowledge_report_mailbox_delivery(report_id, thread_id)
    }

    pub(crate) fn release_terminal_report_claim(&self, report_id: &ResponseItemId) -> bool {
        self.wake_coordinator.release_mailbox_claim(report_id)
    }

    pub(crate) fn terminal_report_delivery_guard(
        &self,
        report_id: ResponseItemId,
    ) -> TerminalReportDeliveryGuard {
        self.wake_coordinator.delivery_guard(report_id)
    }

    pub(crate) fn discard_stale_terminal_report(&self, report_id: &ResponseItemId) -> bool {
        self.wake_coordinator.discard_report_if_stale(report_id)
    }

    pub(crate) fn begin_reserved_generation_operation(
        &self,
        thread_id: ThreadId,
    ) -> codex_protocol::error::Result<Arc<super::coordinator::GenerationOperation>> {
        let assignment = self
            .wake_coordinator
            .current_assignment(thread_id)
            .ok_or_else(|| {
                codex_protocol::error::CodexErr::InvalidRequest(
                    "child assignment was cancelled before startup".to_owned(),
                )
            })?;
        self.wake_coordinator
            .begin_generation_operation(&assignment)
            .map_err(|error| codex_protocol::error::CodexErr::InvalidRequest(error.to_owned()))
    }

    pub(crate) fn retain_assignment_finalization(
        &self,
        assignment: &AgentAssignmentId,
    ) -> Option<Arc<super::coordinator::GenerationOperation>> {
        self.wake_coordinator
            .begin_generation_operation(assignment)
            .ok()
    }

    pub(crate) async fn classify_wake_turn_end(
        &self,
        assignment: &AgentAssignmentId,
        turn_id: &str,
        disposition: TurnEndDisposition,
    ) -> Result<AssignmentPhase, &'static str> {
        if !disposition.is_error() {
            return self
                .wake_coordinator
                .classify_turn_end(assignment, turn_id, disposition);
        }
        let classification = self.prepare_wake_turn_end(assignment, turn_id, disposition, || {})?;
        Ok(self.finish_wake_turn_end(assignment, classification).await)
    }

    pub(crate) fn prepare_wake_turn_end(
        &self,
        assignment: &AgentAssignmentId,
        turn_id: &str,
        disposition: TurnEndDisposition,
        pause_wakeups: impl FnOnce(),
    ) -> Result<super::coordinator::TurnEndClassification, &'static str> {
        self.wake_coordinator
            .prepare_turn_end(assignment, turn_id, disposition, pause_wakeups)
    }

    pub(crate) async fn finish_wake_turn_end(
        &self,
        assignment: &AgentAssignmentId,
        classification: super::coordinator::TurnEndClassification,
    ) -> AssignmentPhase {
        if let Some(manager) = self.manager.upgrade() {
            let mut descendants =
                std::collections::HashMap::<ThreadId, Vec<tokio::sync::watch::Receiver<()>>>::new();
            for (thread_id, completion) in classification.cancelled_descendants {
                let completions = descendants.entry(thread_id).or_default();
                if let Some(completion) = completion {
                    completions.push(completion);
                }
            }
            futures::future::join_all(descendants.into_iter().map(|(thread_id, completions)| {
                let manager = Arc::clone(&manager);
                async move {
                    stop_cancelled_descendant(&manager, thread_id).await;
                    for mut completion in completions {
                        // No sender publishes values: closure means startup and async cleanup ended.
                        let _ = completion.changed().await;
                    }
                    // Startup may have published after the first lookup; its guard now ended.
                    stop_cancelled_descendant(&manager, thread_id).await;
                    let _ = manager.remove_thread(&thread_id).await;
                    self.forget_v2_residency(thread_id);
                    self.registry.release_spawned_thread(thread_id);
                }
            }))
            .await;
        }
        if !classification.undelivered_reports.is_empty() {
            let control = self.control(assignment.thread_id.into());
            for (child_thread_id, mut communication) in classification.undelivered_reports {
                // Plain mail outlives the ended assignment; the next turn reads it once.
                communication.id = Some(ResponseItemId::with_suffix("msg", Uuid::now_v7()));
                communication.trigger_turn = false;
                if let Err(error) = control
                    .deliver_polling_completion(
                        assignment.thread_id,
                        child_thread_id,
                        communication,
                    )
                    .await
                {
                    tracing::warn!(
                        %error,
                        thread_id = %assignment.thread_id,
                        "failed to keep a child report after a turn failure"
                    );
                }
            }
        }
        classification.phase
    }

    pub(crate) fn wake_assignment_status(&self, thread_id: ThreadId) -> Option<AgentStatus> {
        self.wake_coordinator.assignment_status(thread_id)
    }

    pub(crate) fn wake_report_ids_in_prompt(
        &self,
        assignment: &AgentAssignmentId,
        prompt_input: &[ResponseItem],
    ) -> Vec<ResponseItemId> {
        self.wake_coordinator
            .report_ids_in_prompt(assignment, prompt_input)
    }

    pub(crate) fn has_recorded_wake_reports(&self, assignment: &AgentAssignmentId) -> bool {
        self.wake_coordinator.has_recorded_reports(assignment)
    }

    pub(crate) fn requeue_recorded_wake_reports_missing_from_history(
        &self,
        assignment: &AgentAssignmentId,
        history_ids: &std::collections::HashSet<ResponseItemId>,
    ) -> bool {
        self.wake_coordinator
            .requeue_recorded_reports_missing_from_history(assignment, history_ids)
    }

    pub(crate) async fn wait_for_queue_only_wake_reports_enqueued_for_thread(
        &self,
        thread_id: ThreadId,
    ) {
        if !self.wake_mode_enabled() {
            return;
        }
        if let Some(assignment) = self.wake_coordinator.current_assignment(thread_id) {
            self.wake_coordinator
                .wait_for_queue_only_reports_enqueued(&assignment)
                .await;
        }
    }

    pub(crate) fn is_current_waiting_assignment(&self, assignment: &AgentAssignmentId) -> bool {
        self.wake_coordinator
            .is_current_waiting_assignment(assignment)
    }

    pub(crate) fn current_wake_assignment(&self, thread_id: ThreadId) -> Option<AgentAssignmentId> {
        self.wake_coordinator.current_assignment(thread_id)
    }

    pub(crate) fn current_open_wake_assignment(
        &self,
        thread_id: ThreadId,
    ) -> Option<AgentAssignmentId> {
        self.wake_coordinator.current_open_assignment(thread_id)
    }

    /// Named work holding `assignment` open, with children labelled by agent path, from one
    /// coordinator snapshot; `None` when `assignment` is not current.
    pub(crate) fn named_pending_work(
        &self,
        assignment: &AgentAssignmentId,
        asking_cell: Option<&str>,
    ) -> Option<NamedPendingWork<String>> {
        let work = self
            .wake_coordinator
            .named_pending_work(assignment, asking_cell)?;
        let children = work
            .children
            .into_iter()
            .map(|thread_id| {
                self.registry
                    .agent_metadata_for_thread(thread_id)
                    .and_then(|metadata| metadata.agent_path)
                    .map_or_else(|| thread_id.to_string(), |path| path.to_string())
            })
            .collect();
        Some(NamedPendingWork {
            children,
            completions: work.completions,
        })
    }

    pub(crate) fn reserve_owned_work(
        &self,
        owner: &Arc<crate::session::session::Session>,
        turn: &crate::session::turn_context::TurnContext,
        call_id: &str,
        kind: super::WorkKind,
        retained_cell: Option<&super::OwnedWorkRegistration>,
    ) -> Result<super::OwnedWorkRegistration, &'static str> {
        if self.shutdown.is_cancelled() || self.ensure_agent_not_closed(owner.thread_id()).is_err()
        {
            return Err("work owner is shutting down");
        }
        self.work_lifecycle.reserve_producer(
            owner.thread_id(),
            &turn.sub_id,
            call_id,
            turn.agent_assignment.get(),
            kind,
            retained_cell,
        )
    }

    pub(crate) fn has_live_owned_work(&self, owner: ThreadId) -> bool {
        self.work_lifecycle.has_live_registrations(owner)
    }

    pub(crate) fn has_ready_owned_completions(&self, assignment: &AgentAssignmentId) -> bool {
        self.wake_coordinator
            .has_ready_owned_completions(assignment)
    }

    pub(crate) fn acknowledge_finite_terminal_hint(
        &self,
        assignment: &AgentAssignmentId,
        turn_id: &str,
    ) {
        self.wake_coordinator
            .acknowledge_finite_terminal_hint(assignment, turn_id);
    }

    pub(crate) fn continue_owned_completion(
        &self,
        id: &AgentAssignmentId,
        turn_id: &str,
    ) -> Result<(), &'static str> {
        self.wake_coordinator.continue_owned_completion(id, turn_id)
    }

    pub(crate) fn observe_owned_completions(
        &self,
        assignment: &AgentAssignmentId,
        store: &Arc<crate::session::async_completion::AsyncCompletions>,
    ) {
        self.wake_coordinator
            .observe_owned_completions(assignment, store);
    }

    pub(crate) fn admit_owned_completion<T>(
        &self,
        assignment: &AgentAssignmentId,
        turn_id: &str,
        store: &Arc<crate::session::async_completion::AsyncCompletions>,
        admit: impl FnOnce() -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        self.wake_coordinator
            .admit_owned_completion(assignment, turn_id, store, admit)
    }

    #[cfg(test)]
    pub(crate) fn accept_wake_reports(
        &self,
        assignment: &AgentAssignmentId,
        report_ids: &[ResponseItemId],
    ) -> usize {
        self.wake_coordinator.accept_reports(assignment, report_ids)
    }

    pub(crate) fn accept_wake_reports_for_turn(
        &self,
        assignment: &AgentAssignmentId,
        report_ids: &[ResponseItemId],
        turn: &crate::session::turn_context::TurnContext,
    ) {
        self.wake_coordinator
            .accept_reports_for_turn(assignment, report_ids, Some(turn));
    }

    pub(crate) fn hold_report_during_drain(
        &self,
        turn: &crate::session::turn_context::TurnContext,
    ) -> Option<super::coordinator::ReportingDrainHold> {
        let assignment = turn.agent_assignment.get()?;
        let hold = crate::thread_manager::FiniteWorkHold::for_turn(turn)?;
        Some(
            self.wake_coordinator
                .hold_report_during_drain(assignment, hold),
        )
    }

    pub(crate) fn mark_wake_report_recorded(&self, report_id: &ResponseItemId) -> bool {
        self.wake_coordinator.mark_report_recorded(report_id)
    }

    pub(crate) fn terminal_wake_assignment_for_turn(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
    ) -> Option<AgentAssignmentId> {
        self.wake_coordinator
            .terminal_assignment_for_turn(thread_id, turn_id)
    }

    pub(crate) fn interrupt_idle_wake_assignment(
        &self,
        thread_id: ThreadId,
        terminal_turn_id: &str,
    ) -> Option<AgentAssignmentId> {
        let assignment = self.wake_coordinator.current_assignment(thread_id)?;
        self.wake_coordinator
            .interrupt_idle_assignment(&assignment, terminal_turn_id)
            .ok()
            .filter(|interrupted| *interrupted)
            .map(|_| assignment)
    }

    pub(crate) fn hand_off_wake_turn(
        &self,
        thread_id: ThreadId,
        from_turn_id: &str,
        to_turn_id: &str,
    ) {
        self.wake_coordinator
            .hand_off_running_turn(thread_id, from_turn_id, to_turn_id);
    }

    /// Gives back the assignment a turn that never started holds. A child generation its waiting
    /// parent is left waiting on reports its interruption to that parent instead.
    pub(crate) fn release_unstarted_wake_turn(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        agent_path: Option<AgentPath>,
    ) {
        if let Some(child) = self
            .wake_coordinator
            .release_unstarted_turn(thread_id, turn_id)
        {
            self.publish_waiting_parent_report(
                child,
                agent_path,
                crate::session_prefix::UNSTARTED_CHILD_NOTE,
            );
        }
    }

    pub(crate) fn begin_wake_assignment_for_turn(
        &self,
        thread_id: ThreadId,
        source: &SessionSource,
        turn_id: &str,
        allow_new_generation: bool,
    ) -> Result<Option<AgentAssignmentId>, &'static str> {
        if !self.wake_mode_enabled() {
            return Ok(None);
        }

        if !source.is_non_root_agent() {
            self.register_session_root(thread_id, /*current_parent_thread_id*/ None);
        }

        let current = self.wake_coordinator.current_assignment(thread_id);
        let existing_parent = current
            .as_ref()
            .and_then(|id| self.wake_coordinator.parent_assignment(id));
        let parent_thread_id = source.parent_thread_id();
        let current_is_open = current
            .as_ref()
            .is_some_and(|id| self.wake_coordinator.is_current_open_assignment(id));
        let parent = if current_is_open {
            existing_parent
        } else if let Some(parent_thread_id) = parent_thread_id {
            // Follow-up lineage may name a sibling caller's turn. Assignment ownership always
            // follows the spawn parent, including when the previous child report was consumed.
            let parent = if allow_new_generation {
                self.wake_coordinator
                    .current_assignment(parent_thread_id)
                    .filter(|id| self.wake_coordinator.is_current_open_assignment(id))
            } else {
                existing_parent.filter(|id| self.wake_coordinator.is_current_open_assignment(id))
            };
            if parent.is_none() {
                return Err("parent assignment is not active for this turn");
            }
            parent
        } else {
            None
        };

        let assignment = self
            .wake_coordinator
            .begin_or_continue_assignment(thread_id, parent, turn_id, allow_new_generation)
            .map(Some)?;
        if let Some(assignment) = assignment.as_ref() {
            self.wake_coordinator
                .request_wake_for_pending_mailbox_reports(assignment);
        }
        Ok(assignment)
    }

    pub(super) fn without_wake_dispatcher(&self) -> Self {
        let mut runtime = self.clone();
        runtime.wake_dispatcher = None;
        runtime
    }

    /// Shares the tree's trace with a new or reloaded child runtime.
    pub(crate) async fn parent_rollout_thread_trace(
        &self,
        session_source: &SessionSource,
    ) -> ThreadTraceContext {
        let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id, ..
        }) = session_source
        else {
            return ThreadTraceContext::disabled();
        };
        let Some(manager) = self.manager.upgrade() else {
            return ThreadTraceContext::disabled();
        };
        // Reattach reloaded children through the v2 root: their immediate parent
        // may also be evicted. V1 has no registered root, so it uses the parent.
        let trace_owner = self
            .registry
            .agent_id_for_path(&AgentPath::root())
            .unwrap_or(*parent_thread_id);
        manager
            .get_thread(trace_owner)
            .await
            .ok()
            .filter(|thread| thread.is_running())
            .map(|thread| thread.session.services.rollout_thread_trace.clone())
            .unwrap_or_else(ThreadTraceContext::disabled)
    }

    pub(crate) fn root_thread_instructions_provider(
        &self,
        root_thread_id: ThreadId,
        provider: Option<Arc<dyn ThreadInstructionsProvider>>,
    ) -> Option<Arc<dyn ThreadInstructionsProvider>> {
        let provider = match self.manager.upgrade() {
            Some(manager) => manager.shared_thread_instructions_provider(root_thread_id, provider),
            None => provider,
        };
        if let Some(provider) = provider
            .as_ref()
            .filter(|provider| provider.share_with_subagents())
        {
            let _ = self
                .shared_thread_instructions_provider
                .set(Arc::clone(provider));
        }
        provider
    }
}

async fn stop_cancelled_descendant(manager: &ThreadManagerState, thread_id: ThreadId) {
    if let Ok(thread) = manager.get_thread(thread_id).await {
        if let Err(error) = thread.shutdown_and_wait().await {
            tracing::warn!(%error, %thread_id, "failed to request cancelled descendant shutdown");
        }
        thread.wait_until_terminated().await;
    }
}
#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
