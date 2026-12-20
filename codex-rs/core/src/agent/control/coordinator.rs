//! Bounded, root-owned coordination state for delegated assignments and reports.

use crate::config::Config;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::InterAgentCommunication;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::Notify;
use uuid::Uuid;

mod assignments;
mod owned_work;
pub(crate) use assignments::AssignmentReservation;
pub(crate) use owned_work::NamedPendingWork;
mod reports;
pub(crate) use reports::ClaimedTerminalReport;
pub(crate) use reports::ReportingDrainHold;
pub(crate) use reports::TerminalReportDeliveryGuard;
pub(crate) use reports::TerminalReportPublication;
mod wake_queue;
pub(crate) use wake_queue::WakeDispatchResult;
use wake_queue::WakeQueue;
mod work_summary;
pub(crate) use work_summary::TreeWorkSummary;

pub(crate) const MAX_OUTSTANDING_ASSIGNMENTS: usize = 1_024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AgentAssignmentId {
    pub(crate) thread_id: ThreadId,
    pub(crate) generation: Uuid,
}

pub(crate) struct AssignmentReloadAuthority {
    pub(crate) parent_thread_id: ThreadId,
    pub(crate) root_thread_id: ThreadId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AssignmentPhase {
    Reserved,
    Running,
    Waiting,
    Completed,
    Errored,
    Interrupted,
    Cancelled,
}

impl AssignmentPhase {
    fn is_open(self) -> bool {
        matches!(self, Self::Reserved | Self::Running | Self::Waiting)
    }

    fn is_terminal(self) -> bool {
        !self.is_open()
    }
}

/// Shared cancellation and completion barrier for one assignment generation's operations.
pub(crate) struct GenerationOperation {
    cancellation: tokio_util::sync::CancellationToken,
    _completion: tokio::sync::watch::Sender<()>,
}

impl GenerationOperation {
    fn new() -> (Arc<Self>, tokio::sync::watch::Receiver<()>) {
        let (completion, receiver) = tokio::sync::watch::channel(());
        (
            Arc::new(Self {
                cancellation: tokio_util::sync::CancellationToken::new(),
                _completion: completion,
            }),
            receiver,
        )
    }

    pub(crate) async fn cancelled(&self) {
        self.cancellation.cancelled().await;
    }
}

#[derive(Clone)]
struct SpawnCleanup {
    thread_id: ThreadId,
    operation: std::sync::Weak<GenerationOperation>,
    completion: tokio::sync::watch::Receiver<()>,
}

/// How a running assignment's active turn came to hold it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveTurnOrigin {
    /// The turn created this generation.
    NewGeneration,
    /// The turn resumed the assignment from `Waiting`.
    Waiting,
    /// The turn took over a running assignment no turn held, such as a committed child's first
    /// turn.
    Unheld,
}

/// A child generation marked Interrupted, rather than released, because its parent was waiting
/// on it when the child was given back unstarted or closed. Only its terminal report can end the
/// parent's wait, so the caller publishes that report under `terminal_turn_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InterruptedChild {
    pub(crate) assignment: AgentAssignmentId,
    pub(crate) terminal_turn_id: String,
}

pub(crate) struct TurnEndClassification {
    pub(crate) phase: AssignmentPhase,
    pub(crate) newly_classified: bool,
    pub(crate) cancelled_descendants: Vec<(ThreadId, Option<tokio::sync::watch::Receiver<()>>)>,
    /// Unrecorded child reports from a failed turn that detached its descendants, each with the
    /// sending child's thread. They must be redelivered as ordinary mail for the next turn.
    pub(crate) undelivered_reports: Vec<(ThreadId, InterAgentCommunication)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnEndDisposition {
    Succeeded,
    /// The turn failed; its assignment errors and its descendants are cancelled and stopped.
    Errored,
    /// The assignment ends as errored and pauses wakeups. Descendants detach and keep running,
    /// and unrecorded child reports are returned for the next turn.
    ErroredPreservingDescendants,
    Interrupted,
    Cancelled,
}

impl TurnEndDisposition {
    /// The disposition of a turn that ended with `error`.
    pub(crate) fn for_turn_error(error: &ErrorEvent) -> Self {
        match error.codex_error_info.as_ref() {
            // The parent's context or provider quota can be exhausted while children still
            // have room to finish. Leave retry decisions to the caller.
            Some(CodexErrorInfo::ContextWindowExceeded | CodexErrorInfo::UsageLimitExceeded) => {
                Self::ErroredPreservingDescendants
            }
            Some(info) if info.is_transient() => Self::ErroredPreservingDescendants,
            _ => Self::Errored,
        }
    }

    pub(crate) fn is_error(self) -> bool {
        matches!(self, Self::Errored | Self::ErroredPreservingDescendants)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportDeliveryState {
    PendingMailbox,
    Claimed,
    Enqueued,
    Recorded,
}

struct Assignment {
    /// Derived from the authoritative lifecycle map, updated under lifecycle -> wake locks.
    finite_owned_producers: usize,
    finite_terminal_revision: u64,
    acknowledged_finite_terminal_revision: u64,
    /// A bound wake that never starts restores the acknowledgement it took.
    bound_finite_hint: Option<(u64, u64)>,
    owned_completions: std::sync::Weak<crate::session::async_completion::AsyncCompletions>,
    parent: Option<AgentAssignmentId>,
    phase: AssignmentPhase,
    direct_children: HashSet<AgentAssignmentId>,
    active_turn_id: Option<String>,
    /// What `active_turn_id` found when it took the assignment, so a turn that never starts can
    /// leave the assignment as it found it.
    active_turn_origin: ActiveTurnOrigin,
    terminal_turn_id: Option<String>,
    terminal_disposition: Option<TurnEndDisposition>,
    last_classified_phase: Option<AssignmentPhase>,
    terminal_report_id: Option<ResponseItemId>,
    counts_toward_limit: bool,
    reload_config: Option<Config>,
    spawn_cleanups: Vec<SpawnCleanup>,
    in_flight: Option<(
        std::sync::Weak<crate::agent::control::GenerationOperation>,
        tokio::sync::watch::Receiver<()>,
    )>,
}

struct TerminalReport {
    child: AgentAssignmentId,
    parent: AgentAssignmentId,
    terminal_turn_id: String,
    communication: InterAgentCommunication,
    delivery: ReportDeliveryState,
    mailbox_inserted: bool,
    drain_hold: Option<Arc<crate::thread_manager::FiniteWorkHold>>,
}

#[derive(Default)]
pub(super) struct CoordinatorState {
    current_by_thread: HashMap<ThreadId, AgentAssignmentId>,
    assignments: HashMap<AgentAssignmentId, Assignment>,
    reports: HashMap<ResponseItemId, TerminalReport>,
    reporting_drain_holds: HashMap<AgentAssignmentId, Arc<crate::thread_manager::FiniteWorkHold>>,
    pending_by_parent: HashMap<AgentAssignmentId, VecDeque<ResponseItemId>>,
    wake_queue: WakeQueue,
    outstanding_assignments: usize,
    pending_unconsumable_completions: Vec<(
        AgentAssignmentId,
        std::sync::Weak<crate::session::async_completion::AsyncCompletions>,
    )>,
}

impl CoordinatorState {
    pub(super) fn note_assignment_unconsumable(
        &mut self,
        id: &AgentAssignmentId,
        store: &std::sync::Weak<crate::session::async_completion::AsyncCompletions>,
    ) {
        if store.strong_count() > 0 {
            self.pending_unconsumable_completions
                .push((id.clone(), store.clone()));
        }
    }
}

/// The runtime shares this coordinator across every resident session in an agent tree.
#[derive(Default)]
pub(crate) struct AgentWakeCoordinator {
    state: Mutex<CoordinatorState>,
    wake_events: Notify,
    wake_event_epoch: AtomicU64,
}

impl AgentWakeCoordinator {
    fn lock_state(&self) -> CoordinatorGuard<'_> {
        CoordinatorGuard {
            coordinator: self,
            state: self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            summary_before_mutation: None,
            deferred_unconsumable: DeferredUnconsumableCompletions::default(),
        }
    }

    pub(super) fn wake_event_epoch(&self) -> u64 {
        self.wake_event_epoch.load(Ordering::Acquire)
    }

    /// Advances the event epoch under the state lock so a reader holding the lock sees an epoch
    /// that matches the state it reads.
    fn signal_wake_event_locked(&self, _state: &CoordinatorState) {
        self.wake_event_epoch.fetch_add(1, Ordering::AcqRel);
        self.wake_events.notify_waiters();
    }

    pub(super) fn signal_wake_event(&self) {
        let state = self.lock_state();
        self.signal_wake_event_locked(&state);
    }

    pub(super) async fn wait_for_wake_event_after(&self, observed_epoch: u64) {
        loop {
            let notified = self.wake_events.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.wake_event_epoch() != observed_epoch {
                return;
            }
            notified.await;
            if self.wake_event_epoch() != observed_epoch {
                return;
            }
        }
    }
}

#[derive(Default)]
struct DeferredUnconsumableCompletions(
    Vec<(
        AgentAssignmentId,
        std::sync::Weak<crate::session::async_completion::AsyncCompletions>,
    )>,
);

impl Drop for DeferredUnconsumableCompletions {
    fn drop(&mut self) {
        for (assignment, store) in std::mem::take(&mut self.0) {
            if let Some(store) = store.upgrade() {
                store.mark_assignment_unconsumable(&assignment);
            }
        }
    }
}

/// Holds the coordinator lock. The first mutable access records the tree work summary, and
/// dropping the guard advances the event epoch, still under the lock, if that summary changed.
/// Every summary change is therefore visible to `wait_for_wake_event_after` waiters.
pub(super) struct CoordinatorGuard<'a> {
    coordinator: &'a AgentWakeCoordinator,
    state: MutexGuard<'a, CoordinatorState>,
    summary_before_mutation: Option<TreeWorkSummary>,
    // Declared after `state` so `MutexGuard` drops (unlocking the coordinator) before any
    // completion store cleanup acquires locks or drops `OwnedWorkRegistration` handles.
    deferred_unconsumable: DeferredUnconsumableCompletions,
}

impl CoordinatorGuard<'_> {
    /// Advances the event epoch for a change that the work summary does not capture.
    pub(super) fn signal_wake_event(&self) {
        self.coordinator.signal_wake_event_locked(&self.state);
    }
}

impl Deref for CoordinatorGuard<'_> {
    type Target = CoordinatorState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for CoordinatorGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if self.summary_before_mutation.is_none() {
            self.summary_before_mutation = Some(self.state.work_summary());
        }
        &mut self.state
    }
}

impl Drop for CoordinatorGuard<'_> {
    fn drop(&mut self) {
        if let Some(before) = self.summary_before_mutation.take()
            && before != self.state.work_summary()
        {
            self.coordinator.signal_wake_event_locked(&self.state);
        }
        self.deferred_unconsumable.0 =
            std::mem::take(&mut self.state.pending_unconsumable_completions);
    }
}

#[cfg(test)]
#[path = "coordinator_tests.rs"]
mod tests;
