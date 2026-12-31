//! Multi-agent picker navigation and labeling state for the TUI app.
//!
//! This module exists to keep the pure parts of multi-agent navigation out of [`crate::app::App`].
//! It owns the stable spawn-order cache used by the `/subagents` picker, keyboard next/previous
//! navigation, and the contextual footer label for the thread currently being watched.
//!
//! Responsibilities here are intentionally narrow:
//! - remember picker entries and their first-seen order
//! - remember which V2 child threads are owned by their parent agent
//! - answer traversal questions like "what is the next thread?"
//! - derive user-facing picker/footer text from cached thread metadata
//!
//! Responsibilities that stay in `App`:
//! - discovering threads from the backend
//! - deciding which thread is currently displayed
//! - mutating UI state such as switching threads or updating the footer widget
//!
//! The key invariant is that traversal follows first-seen spawn order rather than thread-id sort
//! order. Once a thread id is observed it keeps its place in the cycle even if the entry is later
//! updated or marked closed. Archived entries retain their metadata but leave the visible cycle.

use super::agent_picker_state::AgentPickerState;
use crate::multi_agents::AgentPickerThreadEntry;
use crate::multi_agents::SubAgentActivityDisplay;
use crate::multi_agents::format_agent_picker_item_name;
use crate::multi_agents::next_agent_shortcut;
use crate::multi_agents::previous_agent_shortcut;
use codex_app_server_protocol::ServerNotification;
use codex_protocol::ThreadId;
use ratatui::text::Span;
use std::collections::HashMap;
use std::collections::HashSet;
use uuid::Uuid;

mod session_subagents;

/// Small state container for multi-agent picker ordering and labeling.
///
/// `App` owns thread lifecycle and UI side effects. This type keeps the pure rules for stable
/// spawn-order traversal, picker copy, and active-agent labels together and separately testable.
///
/// The core invariant is that `order` records first-seen thread ids exactly once, while `threads`
/// stores the latest metadata for those ids. Mutation is intentionally funneled through `upsert`,
/// `mark_closed`, and `clear` so those two collections do not drift semantically even if they are
/// temporarily out of sync during teardown races.
#[derive(Debug, Default)]
pub(crate) struct AgentNavigationState {
    /// Latest picker metadata for each tracked thread id.
    threads: HashMap<ThreadId, AgentPickerThreadEntry>,
    /// Pending work is lifecycle state, independent of picker details and visibility.
    pending_work: HashMap<ThreadId, Vec<crate::multi_agents::AgentPendingJob>>,
    pending_work_requests: HashMap<ThreadId, Uuid>,
    /// Last known jobs remain visible while refreshes are pending or unavailable.
    pending_work_unknown: HashSet<ThreadId>,
    /// Bounded row details and freshness guards for asynchronous picker refreshes.
    pub(super) picker_state: AgentPickerState,
    /// First-seen order for keyboard cycling. The picker groups waiting threads first.
    order: Vec<ThreadId>,
    /// Threads with observed terminal liveness that must not be revived by delayed activity.
    stopped_threads: HashSet<ThreadId>,
    /// Spawned child threads whose instructions are owned by their parent agent.
    parent_owned_threads: HashSet<ThreadId>,
    picker_excluded_threads: HashSet<ThreadId>,
    /// Local dismissal never changes backend liveness or saved history.
    dismissed_threads: HashSet<ThreadId>,
    /// Spawned children with no observed turn yet; local dismissal skips them.
    awaiting_first_turn: HashSet<ThreadId>,
    /// Children seen running, finishing, or failing; late spawn hints cannot mark them pending.
    turn_observed: HashSet<ThreadId>,
    /// Confirmed spawned descendants, including legacy children without agent paths.
    subagent_threads: HashSet<ThreadId>,
    /// Direct spawn parent for tracked subagent threads (`child -> parent`).
    parent_threads: HashMap<ThreadId, ThreadId>,
    /// Unloaded descendants awaiting the backend's lifecycle; unconfirmed ones close.
    pub(super) unload_checks: HashSet<ThreadId>,
    /// Inactive threads with an approval outstanding in their event store.
    pub(super) pending_approvals: HashSet<ThreadId>,
    /// Coalesces root refreshes while rejecting replies from a previous session.
    pub(super) picker_refresh: Option<AgentPickerRefreshState>,
    /// Ancestry discovery is queued or needed for a child observed while parked.
    pub(super) needs_discovery: bool,
    /// A successful loaded-thread search need not be repeated until the next visit.
    pub(super) backfilled: bool,
}

/// Direction of keyboard traversal through the first-seen order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentNavigationDirection {
    /// Move toward the entry that was seen earlier in spawn order, wrapping at the front.
    Previous,
    /// Move toward the entry that was seen later in spawn order, wrapping at the end.
    Next,
}

#[derive(Clone, Copy)]
pub(super) enum AgentPickerThreadVisibility {
    Visible,
    Hidden,
}

impl AgentPickerThreadVisibility {
    pub(super) fn for_notification(notification: &ServerNotification) -> Option<Self> {
        match notification {
            ServerNotification::ThreadArchived(_) => Some(Self::Hidden),
            ServerNotification::ThreadUnarchived(_) => Some(Self::Visible),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(super) struct AgentPickerRefreshState {
    pub(super) root: ThreadId,
    request_id: Uuid,
    pub(super) visibility_changed_threads: HashSet<ThreadId>,
    pub(super) follow_up_requested: bool,
}

impl AgentNavigationState {
    /// Keep the known children for immediate request replay. An outstanding
    /// picker response from the previous visit is no longer authoritative.
    pub(super) fn begin_visit(&mut self, root: ThreadId, parent_owned: bool) {
        if parent_owned {
            self.mark_parent_owned(root);
        } else {
            self.parent_owned_threads.remove(&root);
        }
        self.backfilled = false;
        self.needs_discovery |= self.picker_refresh.take().is_some();
    }

    pub(crate) fn begin_picker_refresh(&mut self, thread_id: ThreadId) -> Option<Uuid> {
        if self
            .picker_refresh
            .as_ref()
            .is_some_and(|refresh| refresh.root == thread_id)
        {
            return None;
        }
        let request_id = Uuid::new_v4();
        self.needs_discovery = false;
        self.picker_refresh = Some(AgentPickerRefreshState {
            root: thread_id,
            request_id,
            visibility_changed_threads: HashSet::new(),
            follow_up_requested: false,
        });
        Some(request_id)
    }

    pub(crate) fn queue_picker_refresh(&mut self, thread_id: ThreadId) -> bool {
        let Some(refresh) = self.picker_refresh.as_mut() else {
            return false;
        };
        if refresh.root != thread_id {
            return false;
        }
        refresh.follow_up_requested = true;
        true
    }

    pub(crate) fn finish_picker_refresh(
        &mut self,
        thread_id: ThreadId,
        request_id: Uuid,
    ) -> Option<AgentPickerRefreshState> {
        if !self
            .picker_refresh
            .as_ref()
            .is_some_and(|refresh| refresh.root == thread_id && refresh.request_id == request_id)
        {
            return None;
        }
        self.picker_refresh.take()
    }

    /// Returns the cached picker entry for a specific thread id.
    ///
    /// Callers use this when they already know which thread they care about and need the last
    /// metadata captured for picker or footer rendering. If a caller assumes every tracked thread
    /// must be present here, shutdown races can turn that assumption into a panic elsewhere, so
    /// this stays optional.
    pub(crate) fn get(&self, thread_id: &ThreadId) -> Option<&AgentPickerThreadEntry> {
        self.threads.get(thread_id)
    }

    pub(crate) fn picker_details(
        &self,
        thread_id: &ThreadId,
    ) -> Option<&crate::multi_agents::AgentPickerThreadDetails> {
        self.picker_state.details(thread_id)
    }

    pub(crate) fn begin_picker_preview_generation(&mut self, root: ThreadId) -> Uuid {
        self.picker_state.ensure_preview_generation(root)
    }

    pub(crate) fn start_picker_preview_generation(&mut self, root: ThreadId) -> Uuid {
        self.picker_state.start_preview_generation(root)
    }

    pub(crate) fn begin_preview_backfill(&mut self, thread_id: ThreadId) -> Option<u64> {
        self.picker_state.begin_preview_backfill(thread_id)
    }

    pub(crate) fn finish_preview_backfill(
        &mut self,
        root: ThreadId,
        generation: Uuid,
        thread_id: ThreadId,
        revision: u64,
        result: Result<Option<String>, String>,
    ) {
        self.picker_state
            .finish_preview_backfill(root, generation, thread_id, revision, result);
    }

    #[cfg(test)]
    pub(crate) fn set_response_preview(&mut self, thread_id: ThreadId, preview: Option<String>) {
        self.picker_state.set_response_preview(thread_id, preview);
    }

    pub(crate) fn note_completed_preview_turn(
        &mut self,
        thread_id: ThreadId,
        turn_id: &str,
        preview: Option<String>,
    ) -> bool {
        self.picker_state
            .note_completed_preview_turn(thread_id, turn_id, preview)
    }

    pub(crate) fn set_context_usage(
        &mut self,
        thread_id: ThreadId,
        context_usage: Option<crate::multi_agents::AgentPickerContextUsage>,
    ) {
        self.picker_state
            .set_context_usage(thread_id, context_usage);
    }

    pub(crate) fn set_context_snapshot(
        &mut self,
        thread_id: ThreadId,
        snapshot: codex_app_server_protocol::ThreadContextUsage,
    ) {
        self.picker_state.set_context_snapshot(thread_id, snapshot);
    }

    pub(crate) fn invalidate_pending_jobs(&mut self) {
        for &thread_id in self.threads.keys() {
            self.pending_work_requests.insert(thread_id, Uuid::new_v4());
            self.pending_work_unknown.insert(thread_id);
            self.picker_state.set_pending_jobs(thread_id, None);
        }
    }

    pub(crate) fn pending_jobs(
        &self,
        thread_id: &ThreadId,
    ) -> Option<&[crate::multi_agents::AgentPendingJob]> {
        self.pending_work
            .get(thread_id)
            .filter(|jobs| !jobs.is_empty() || !self.pending_work_unknown.contains(thread_id))
            .map(Vec::as_slice)
    }

    pub(crate) fn begin_pending_jobs_request(&mut self, thread_id: ThreadId) -> Uuid {
        let request = Uuid::new_v4();
        self.pending_work_requests.insert(thread_id, request);
        request
    }

    pub(crate) fn pending_work_is_known_empty(&self, thread_id: &ThreadId) -> bool {
        !self.pending_work_unknown.contains(thread_id)
            && self.pending_jobs(thread_id).is_some_and(<[_]>::is_empty)
    }

    pub(crate) fn is_awaiting_first_turn(&self, thread_id: &ThreadId) -> bool {
        self.awaiting_first_turn.contains(thread_id)
    }

    pub(crate) fn pending_jobs_request_matches(&self, thread_id: ThreadId, request: Uuid) -> bool {
        self.pending_work_requests.get(&thread_id) == Some(&request)
    }

    pub(crate) fn set_pending_jobs(
        &mut self,
        thread_id: ThreadId,
        jobs: Option<Vec<crate::multi_agents::AgentPendingJob>>,
    ) {
        self.begin_pending_jobs_request(thread_id);
        if self.threads.contains_key(&thread_id) {
            if jobs.as_ref().is_some_and(|jobs| !jobs.is_empty())
                && self
                    .threads
                    .get(&thread_id)
                    .is_some_and(|entry| !entry.is_closed)
            {
                self.dismissed_threads.remove(&thread_id);
            }
            match &jobs {
                Some(jobs) => {
                    self.pending_work_unknown.remove(&thread_id);
                    self.pending_work.insert(thread_id, jobs.clone());
                }
                None => {
                    self.pending_work_unknown.insert(thread_id);
                }
            }
            self.picker_state.set_pending_jobs(thread_id, jobs);
        }
    }

    pub(crate) fn set_error(&mut self, thread_id: ThreadId, is_error: bool) {
        if self.threads.contains_key(&thread_id) {
            self.picker_state.set_error(thread_id, is_error);
            if is_error {
                self.note_turn_observed(thread_id);
            }
        }
    }

    pub(crate) fn wrap_up_state(
        &self,
        thread_id: &ThreadId,
    ) -> Option<crate::multi_agents::AgentWrapUpState> {
        self.picker_details(thread_id)
            .and_then(|details| details.wrap_up_state)
    }

    pub(crate) fn set_wrap_up_state(
        &mut self,
        thread_id: ThreadId,
        state: Option<crate::multi_agents::AgentWrapUpState>,
    ) {
        if self.threads.contains_key(&thread_id) || state.is_none() {
            self.picker_state.set_wrap_up_state(thread_id, state);
        }
    }

    pub(crate) fn set_error_from_discovery(&mut self, thread_id: ThreadId, is_error: bool) {
        if self.threads.contains_key(&thread_id) {
            if is_error {
                self.note_turn_observed(thread_id);
            }
            self.picker_state
                .set_error_without_revision(thread_id, is_error);
        }
    }

    pub(crate) fn status_revision_snapshot(&self) -> HashMap<ThreadId, u64> {
        self.picker_state.status_revision_snapshot()
    }

    pub(crate) fn status_revision_matches(
        &self,
        thread_id: ThreadId,
        snapshot: &HashMap<ThreadId, u64>,
    ) -> bool {
        self.picker_state
            .status_revision_matches(thread_id, snapshot)
    }

    pub(crate) fn clear_picker_details(&mut self, thread_id: ThreadId) {
        self.picker_state.clear_details(thread_id);
    }

    pub(crate) fn is_parent_owned(&self, thread_id: ThreadId) -> bool {
        self.parent_owned_threads.contains(&thread_id)
    }

    /// Marks a spawned child thread as view-only for direct user instructions.
    pub(crate) fn mark_parent_owned(&mut self, thread_id: ThreadId) {
        self.parent_owned_threads.insert(thread_id);
    }

    /// Returns whether the picker currently has any visible threads.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.is_empty_matching(|_| true)
    }

    /// Returns whether the picker currently has any visible threads matching `predicate`.
    pub(crate) fn is_empty_matching(&self, predicate: impl Fn(ThreadId) -> bool) -> bool {
        self.threads.keys().all(|id| {
            !predicate(*id)
                || self.picker_excluded_threads.contains(id)
                || self.dismissed_threads.contains(id)
        })
    }

    /// Records the authoritative direct spawn parent for a subagent thread.
    pub(crate) fn set_parent_thread(
        &mut self,
        child_thread_id: ThreadId,
        parent_thread_id: ThreadId,
    ) {
        if child_thread_id == parent_thread_id
            || self.is_descendant_of(parent_thread_id, child_thread_id)
        {
            return;
        }
        self.parent_threads
            .insert(child_thread_id, parent_thread_id);
        self.subagent_threads.insert(child_thread_id);
    }

    /// Records an observed spawn parent only when no parent edge is known yet.
    pub(crate) fn set_parent_thread_if_absent(
        &mut self,
        child_thread_id: ThreadId,
        parent_thread_id: ThreadId,
    ) {
        if !self.parent_threads.contains_key(&child_thread_id) {
            self.set_parent_thread(child_thread_id, parent_thread_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn parent_thread_id(&self, thread_id: ThreadId) -> Option<ThreadId> {
        self.parent_threads.get(&thread_id).copied()
    }

    /// Walks recorded spawn parents upward from `thread_id` (excluding `thread_id` itself) and
    /// returns the first ancestor matching `predicate`.
    pub(crate) fn find_ancestor(
        &self,
        thread_id: ThreadId,
        mut predicate: impl FnMut(ThreadId) -> bool,
    ) -> Option<ThreadId> {
        let mut cursor = thread_id;
        let mut visited = HashSet::new();
        while visited.insert(cursor) {
            let parent = self.parent_threads.get(&cursor).copied()?;
            if predicate(parent) {
                return Some(parent);
            }
            cursor = parent;
        }
        None
    }

    /// Returns whether `thread_id` is a strict descendant of `ancestor` via recorded spawn edges.
    pub(crate) fn is_descendant_of(&self, thread_id: ThreadId, ancestor: ThreadId) -> bool {
        self.find_ancestor(thread_id, |parent| parent == ancestor)
            .is_some()
    }

    /// Returns all known descendants of `ancestor` via recorded spawn edges, ordered deepest-first
    /// so subtree teardown closes children before their parents.
    pub(crate) fn descendants_of(&self, ancestor: ThreadId) -> Vec<ThreadId> {
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for &thread_id in self.order.iter().chain(self.parent_threads.keys()) {
            if seen.insert(thread_id)
                && let Some(depth) = self.depth_below(thread_id, ancestor)
            {
                let order_idx = self
                    .order
                    .iter()
                    .position(|id| *id == thread_id)
                    .unwrap_or(usize::MAX);
                candidates.push((thread_id, depth, order_idx));
            }
        }
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
        candidates.into_iter().map(|(id, _, _)| id).collect()
    }

    fn depth_below(&self, thread_id: ThreadId, ancestor: ThreadId) -> Option<usize> {
        let mut cursor = thread_id;
        let mut visited = HashSet::new();
        let mut depth = 0usize;
        while visited.insert(cursor) {
            let parent = self.parent_threads.get(&cursor).copied()?;
            depth += 1;
            if parent == ancestor {
                return Some(depth);
            }
            cursor = parent;
        }
        None
    }

    /// Inserts or updates a picker entry while preserving first-seen traversal order.
    ///
    /// The key invariant of this module is enforced here: a thread id is appended to `order` only
    /// the first time it is seen. Later updates may change nickname, role, or closed state, but
    /// they must not move the thread in the cycle or keyboard navigation would feel unstable.
    pub(crate) fn upsert(
        &mut self,
        thread_id: ThreadId,
        agent_nickname: Option<String>,
        agent_role: Option<String>,
        is_closed: bool,
    ) {
        if !self.threads.contains_key(&thread_id) {
            self.order.push(thread_id);
            self.picker_state.start_thread(thread_id);
        }
        let (previous_agent_path, previous_is_running) = self
            .threads
            .get(&thread_id)
            .map(|entry| (entry.agent_path.clone(), entry.is_running))
            .unwrap_or((None, false));
        self.threads.insert(
            thread_id,
            AgentPickerThreadEntry {
                agent_nickname,
                agent_role,
                agent_path: previous_agent_path,
                is_running: previous_is_running && !is_closed,
                is_closed,
            },
        );
        if is_closed {
            self.awaiting_first_turn.remove(&thread_id);
        }
    }

    pub(crate) fn record_sub_agent_activity(&mut self, activity: SubAgentActivityDisplay) {
        if !self.threads.contains_key(&activity.thread_id) {
            self.order.push(activity.thread_id);
            self.picker_state.start_thread(activity.thread_id);
        } else {
            self.picker_state.bump_status_revision(activity.thread_id);
        }
        let entry =
            self.threads
                .entry(activity.thread_id)
                .or_insert_with(|| AgentPickerThreadEntry {
                    agent_nickname: None,
                    agent_role: None,
                    agent_path: None,
                    is_running: false,
                    is_closed: false,
                });
        entry.agent_path = Some(activity.agent_path);
        // `Started` reports the spawn, not a turn: the child's first turn may still be pending.
        // `Completed`/`Interrupted` prove a turn ended.
        // A late hint for a child whose turn was already observed must not pin it as pending.
        if !activity.is_running_hint {
            self.awaiting_first_turn.remove(&activity.thread_id);
            self.turn_observed.insert(activity.thread_id);
        } else if !entry.is_closed && !self.turn_observed.contains(&activity.thread_id) {
            self.awaiting_first_turn.insert(activity.thread_id);
        }
        let was_running = entry.is_running;
        // Spawn hints never follow a stop for the same child, so a stopped child stays stopped
        // here; its later turns arrive as turn/status notifications or `Interacted` activity.
        if activity.is_running_hint
            && !entry.is_closed
            && !self.stopped_threads.contains(&activity.thread_id)
        {
            entry.is_running = true;
        } else {
            entry.is_running = false;
            self.stopped_threads.insert(activity.thread_id);
        }
        let is_running = entry.is_running;
        if is_running {
            self.dismissed_threads.remove(&activity.thread_id);
        }
        if was_running != is_running {
            self.picker_state
                .set_wrap_up_state(activity.thread_id, None);
        }
    }

    /// Shows a locally dismissed row again, e.g. after a parent messages the child.
    pub(crate) fn restore_dismissed_thread(&mut self, thread_id: ThreadId) {
        self.dismissed_threads.remove(&thread_id);
    }

    /// Any turn completion, including failures, proves the child has run.
    pub(crate) fn note_turn_completed(&mut self, thread_id: ThreadId) {
        self.note_turn_observed(thread_id);
    }

    /// Marks a spawned child pending unless any of its turns was already observed.
    pub(super) fn note_awaiting_first_turn(&mut self, thread_id: ThreadId) {
        if !self.turn_observed.contains(&thread_id) {
            self.awaiting_first_turn.insert(thread_id);
        }
    }

    fn note_turn_observed(&mut self, thread_id: ThreadId) {
        self.awaiting_first_turn.remove(&thread_id);
        self.turn_observed.insert(thread_id);
    }

    /// Records an authoritative turn start from the thread itself or a backend read.
    ///
    /// Idle V2 children are unloaded with `thread/closed` and reload under the same id for a
    /// follow-up, so a closed row reopens here. Archived rows stay closed.
    pub(crate) fn mark_running(&mut self, thread_id: ThreadId) {
        self.picker_state.bump_status_revision(thread_id);
        let archived = self.picker_excluded_threads.contains(&thread_id);
        if let Some(entry) = self.threads.get_mut(&thread_id)
            && entry.is_closed
        {
            if archived {
                return;
            }
            entry.is_closed = false;
        }
        self.stopped_threads.remove(&thread_id);
        self.set_error(thread_id, /*is_error*/ false);
        self.set_running(thread_id, /*is_running*/ true);
    }

    pub(crate) fn mark_stopped(&mut self, thread_id: ThreadId) {
        self.set_pending_jobs(thread_id, None);
        self.picker_state.set_wrap_up_state(thread_id, None);
        self.picker_state.bump_status_revision(thread_id);
        self.stopped_threads.insert(thread_id);
        self.set_running(thread_id, /*is_running*/ false);
    }

    pub(crate) fn set_running(&mut self, thread_id: ThreadId, is_running: bool) {
        if self
            .threads
            .get(&thread_id)
            .is_some_and(|entry| entry.is_running != is_running)
        {
            self.set_pending_jobs(thread_id, None);
            self.picker_state.set_wrap_up_state(thread_id, None);
        }
        if let Some(entry) = self.threads.get_mut(&thread_id) {
            entry.is_running = is_running;
            if is_running {
                self.dismissed_threads.remove(&thread_id);
                self.awaiting_first_turn.remove(&thread_id);
                self.turn_observed.insert(thread_id);
            }
            self.picker_state.bump_status_revision(thread_id);
        }
    }

    pub(crate) fn set_running_from_discovery(&mut self, thread_id: ThreadId, is_running: bool) {
        if self
            .threads
            .get(&thread_id)
            .is_some_and(|entry| entry.is_running != is_running)
        {
            self.set_pending_jobs(thread_id, None);
            self.picker_state.set_wrap_up_state(thread_id, None);
        }
        if let Some(entry) = self.threads.get_mut(&thread_id) {
            entry.is_running = is_running;
            if is_running {
                self.dismissed_threads.remove(&thread_id);
                self.awaiting_first_turn.remove(&thread_id);
                self.turn_observed.insert(thread_id);
            }
        }
    }

    pub(crate) fn set_agent_path(&mut self, thread_id: ThreadId, agent_path: Option<String>) {
        if let Some(agent_path) = agent_path
            && let Some(entry) = self.threads.get_mut(&thread_id)
        {
            entry.agent_path = Some(agent_path);
        }
    }

    /// Marks a thread as closed without removing it from the traversal cache.
    ///
    /// Closed threads stay in the picker and in spawn order so users can still review them and so
    /// next/previous navigation does not reshuffle around disappearing entries. If a caller "cleans
    /// this up" by deleting the entry instead, wraparound navigation will silently change shape
    /// mid-session.
    pub(crate) fn mark_closed(&mut self, thread_id: ThreadId) {
        self.picker_state.set_wrap_up_state(thread_id, None);
        self.picker_state.bump_status_revision(thread_id);
        self.awaiting_first_turn.remove(&thread_id);
        if let Some(entry) = self.threads.get_mut(&thread_id) {
            entry.is_closed = true;
            entry.is_running = false;
        } else {
            self.upsert(
                thread_id, /*agent_nickname*/ None, /*agent_role*/ None,
                /*is_closed*/ true,
            );
        }
    }

    /// Drops all cached picker state.
    ///
    /// This is used when `App` tears down thread event state and needs the picker cache to return
    /// to a pristine single-session state.
    pub(crate) fn clear(&mut self) {
        let mut picker_state = std::mem::take(&mut self.picker_state);
        picker_state.clear();
        *self = Self {
            picker_state,
            ..Self::default()
        };
    }

    /// Removes a tracked thread entirely from picker metadata and traversal order.
    ///
    /// This is reserved for entries that were only discovered opportunistically and never became
    /// replayable local threads. Keeping those around after the backend confirms they are gone
    /// would leave ghost rows in `/subagents`.
    pub(crate) fn remove(&mut self, thread_id: ThreadId) {
        self.threads.remove(&thread_id);
        self.pending_work.remove(&thread_id);
        self.pending_work_unknown.remove(&thread_id);
        self.pending_work_requests.remove(&thread_id);
        self.picker_state.clear_thread(thread_id);
        self.order.retain(|candidate| *candidate != thread_id);
        self.stopped_threads.remove(&thread_id);
        self.parent_owned_threads.remove(&thread_id);
        self.picker_excluded_threads.remove(&thread_id);
        self.dismissed_threads.remove(&thread_id);
        self.awaiting_first_turn.remove(&thread_id);
        self.turn_observed.remove(&thread_id);
        self.subagent_threads.remove(&thread_id);
        self.parent_threads.remove(&thread_id);
        self.unload_checks.remove(&thread_id);
    }

    /// Returns whether there is at least one tracked thread other than the primary one.
    #[cfg(test)]
    pub(crate) fn has_child_thread(&self, root_thread_id: Option<ThreadId>) -> bool {
        self.has_child_thread_matching(root_thread_id, |_| true)
    }

    /// Returns whether there is at least one tracked thread matching `predicate` other than the
    /// primary one.
    ///
    /// `App` uses this to decide whether the picker should be available even when the collaboration
    /// feature flag is currently disabled, because already-existing sub-agent threads should remain
    /// inspectable.
    pub(crate) fn has_child_thread_matching(
        &self,
        root_thread_id: Option<ThreadId>,
        predicate: impl Fn(ThreadId) -> bool,
    ) -> bool {
        self.threads.keys().any(|thread_id| {
            Some(*thread_id) != root_thread_id
                && predicate(*thread_id)
                && !self.picker_excluded_threads.contains(thread_id)
                && !self.dismissed_threads.contains(thread_id)
        })
    }

    /// Returns live picker rows in the same order users cycle through them.
    ///
    /// The `order` vector is intentionally historical and may briefly contain thread ids that no
    /// longer have cached metadata, so this filters through the map instead of assuming both
    /// collections are perfectly synchronized.
    pub(crate) fn ordered_threads(&self) -> Vec<(ThreadId, &AgentPickerThreadEntry)> {
        self.order
            .iter()
            .filter_map(|thread_id| self.threads.get(thread_id).map(|entry| (*thread_id, entry)))
            .collect()
    }

    pub(crate) fn visible_threads(&self) -> Vec<(ThreadId, &AgentPickerThreadEntry)> {
        self.visible_threads_matching(|_| true)
    }

    pub(crate) fn visible_threads_matching(
        &self,
        predicate: impl Fn(ThreadId) -> bool,
    ) -> Vec<(ThreadId, &AgentPickerThreadEntry)> {
        self.ordered_threads()
            .into_iter()
            .filter(|(thread_id, _)| {
                predicate(*thread_id)
                    && !self.picker_excluded_threads.contains(thread_id)
                    && !self.dismissed_threads.contains(thread_id)
            })
            .collect()
    }

    pub(super) fn pending_approval_threads(&self) -> impl Iterator<Item = ThreadId> + '_ {
        self.pending_approval_threads_matching(|_| true)
    }

    pub(super) fn pending_approval_threads_matching<'a>(
        &'a self,
        predicate: impl Fn(ThreadId) -> bool + 'a,
    ) -> impl Iterator<Item = ThreadId> + 'a {
        self.order.iter().copied().filter(move |id| {
            predicate(*id)
                && self.pending_approvals.contains(id)
                && !self.picker_excluded_threads.contains(id)
        })
    }

    pub(crate) fn set_picker_thread_visibility(
        &mut self,
        thread_id: ThreadId,
        visibility: AgentPickerThreadVisibility,
    ) {
        let track_hidden = self.threads.contains_key(&thread_id) || self.picker_refresh.is_some();
        match visibility {
            AgentPickerThreadVisibility::Visible => self.picker_excluded_threads.remove(&thread_id),
            AgentPickerThreadVisibility::Hidden => {
                self.mark_stopped(thread_id);
                track_hidden && self.picker_excluded_threads.insert(thread_id)
            }
        };
        if let Some(refresh) = self.picker_refresh.as_mut() {
            refresh.visibility_changed_threads.insert(thread_id);
        }
    }

    pub(crate) fn prune_untracked_picker_exclusions(&mut self) {
        self.picker_excluded_threads
            .retain(|thread_id| self.threads.contains_key(thread_id));
    }

    #[cfg(test)]
    pub(crate) fn ordered_path_backed_subagent_threads(
        &self,
        root_thread_id: Option<ThreadId>,
    ) -> Vec<(ThreadId, &AgentPickerThreadEntry)> {
        self.ordered_path_backed_subagent_threads_matching(root_thread_id, |_| true)
    }

    pub(crate) fn ordered_path_backed_subagent_threads_matching(
        &self,
        root_thread_id: Option<ThreadId>,
        predicate: impl Fn(ThreadId) -> bool,
    ) -> Vec<(ThreadId, &AgentPickerThreadEntry)> {
        self.visible_threads_matching(predicate)
            .into_iter()
            .filter(|(thread_id, entry)| {
                Some(*thread_id) != root_thread_id
                    && entry
                        .agent_path
                        .as_deref()
                        .is_some_and(|agent_path| !agent_path.trim().is_empty())
            })
            .collect()
    }

    /// Returns tracked thread ids in first-seen order.
    pub(crate) fn tracked_thread_ids(&self) -> Vec<ThreadId> {
        self.visible_threads()
            .into_iter()
            .map(|(thread_id, _)| thread_id)
            .collect()
    }

    /// Returns tracked thread ids matching `predicate` in first-seen order.
    pub(crate) fn tracked_thread_ids_matching(
        &self,
        predicate: impl Fn(ThreadId) -> bool,
    ) -> Vec<ThreadId> {
        self.visible_threads_matching(predicate)
            .into_iter()
            .map(|(thread_id, _)| thread_id)
            .collect()
    }

    /// Returns the adjacent thread id for keyboard navigation in stable spawn order.
    ///
    /// The caller must pass the thread whose transcript is actually being shown to the user, not
    /// just whichever thread bookkeeping most recently marked active. If the wrong current thread
    /// is supplied, next/previous navigation will jump in a way that feels nondeterministic even
    /// though the cache itself is correct.
    #[cfg(test)]
    pub(crate) fn adjacent_thread_id(
        &self,
        current_displayed_thread_id: Option<ThreadId>,
        direction: AgentNavigationDirection,
    ) -> Option<ThreadId> {
        self.adjacent_thread_id_matching(current_displayed_thread_id, direction, |_| true)
    }

    pub(crate) fn adjacent_thread_id_matching(
        &self,
        current_displayed_thread_id: Option<ThreadId>,
        direction: AgentNavigationDirection,
        predicate: impl Fn(ThreadId) -> bool,
    ) -> Option<ThreadId> {
        let current_thread_id = current_displayed_thread_id?;
        let current_idx = self
            .order
            .iter()
            .position(|thread_id| *thread_id == current_thread_id)?;
        (1..self.order.len()).find_map(|offset| {
            let idx = match direction {
                AgentNavigationDirection::Next => (current_idx + offset) % self.order.len(),
                AgentNavigationDirection::Previous => {
                    (current_idx + self.order.len() - offset) % self.order.len()
                }
            };
            let thread_id = self.order[idx];
            (predicate(thread_id)
                && self.threads.contains_key(&thread_id)
                && !self.picker_excluded_threads.contains(&thread_id)
                && !self.dismissed_threads.contains(&thread_id))
            .then_some(thread_id)
        })
    }

    /// Derives the contextual footer label for the currently displayed thread.
    ///
    /// This intentionally returns `None` until there is more than one tracked thread so
    /// single-thread sessions do not waste footer space restating the obvious. When metadata for
    /// the displayed thread is missing, the label falls back to the same generic naming rules used
    /// by the picker.
    pub(crate) fn active_agent_label(
        &self,
        current_displayed_thread_id: Option<ThreadId>,
        root_thread_id: Option<ThreadId>,
    ) -> Option<String> {
        if self.threads.len() <= 1 {
            return None;
        }

        let thread_id = current_displayed_thread_id?;
        let is_primary = root_thread_id == Some(thread_id);
        Some(
            self.threads
                .get(&thread_id)
                .map(|entry| {
                    if !is_primary
                        && let Some(agent_path) = entry
                            .agent_path
                            .as_deref()
                            .filter(|agent_path| !agent_path.trim().is_empty())
                    {
                        return format!("`{agent_path}`");
                    }
                    format_agent_picker_item_name(
                        entry.agent_nickname.as_deref(),
                        entry.agent_role.as_deref(),
                        is_primary,
                    )
                })
                .unwrap_or_else(|| {
                    format_agent_picker_item_name(
                        /*agent_nickname*/ None, /*agent_role*/ None, is_primary,
                    )
                }),
        )
    }

    /// Builds the `/subagents` picker subtitle from the same canonical bindings used by key handling.
    ///
    /// Keeping this text derived from the actual shortcut helpers prevents the picker copy from
    /// drifting if the bindings ever change on one platform.
    pub(crate) fn picker_subtitle() -> String {
        let previous: Span<'static> = previous_agent_shortcut().into();
        let next: Span<'static> = next_agent_shortcut().into();
        format!(
            "Select an agent to watch. {} previous, {} next.",
            previous.content, next.content
        )
    }

    #[cfg(test)]
    /// Returns only the ordered thread ids for focused tests of traversal invariants.
    ///
    /// This helper exists so tests can assert on ordering without embedding the full picker entry
    /// payload in every expectation.
    pub(crate) fn ordered_thread_ids(&self) -> Vec<ThreadId> {
        self.ordered_threads()
            .into_iter()
            .map(|(thread_id, _)| thread_id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn populated_state() -> (AgentNavigationState, ThreadId, ThreadId, ThreadId) {
        let mut state = AgentNavigationState::default();
        let main_thread_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000101").expect("valid thread");
        let first_agent_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000102").expect("valid thread");
        let second_agent_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000103").expect("valid thread");

        state.upsert(
            main_thread_id,
            /*agent_nickname*/ None,
            /*agent_role*/ None,
            /*is_closed*/ false,
        );
        state.upsert(
            first_agent_id,
            Some("Robie".to_string()),
            Some("explorer".to_string()),
            /*is_closed*/ false,
        );
        state.upsert(
            second_agent_id,
            Some("Bob".to_string()),
            Some("worker".to_string()),
            /*is_closed*/ false,
        );

        (state, main_thread_id, first_agent_id, second_agent_id)
    }

    #[test]
    fn idle_close_targets_skip_busy_subtrees_and_covered_descendants() {
        let mut state = AgentNavigationState::default();
        let root = ThreadId::from_u128(/*value*/ 1);
        let ids = (2..=7).map(ThreadId::from_u128).collect::<Vec<_>>();
        let rows = [
            (ids[0], "/root/idle"),
            (ids[1], "/root/idle/child"),
            (ids[2], "/root/parent"),
            (ids[3], "/root/parent/busy"),
            (ids[4], "/root/closed"),
            (ids[5], "/root/pending"),
        ];
        state.upsert(
            root, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
        );
        for (thread_id, path) in rows {
            state.upsert(
                thread_id,
                /*agent_nickname*/ None,
                /*agent_role*/ None,
                /*is_closed*/ path == "/root/closed",
            );
            state.set_agent_path(thread_id, Some(path.to_string()));
            state.set_pending_jobs(thread_id, Some(Vec::new()));
        }
        state.mark_running(ids[3]);
        state.note_awaiting_first_turn(ids[5]);

        assert_eq!(state.idle_close_targets(root), vec![ids[0]]);
        assert_eq!(
            state
                .session_subtree_threads(root, &[ids[0]])
                .into_iter()
                .collect::<HashSet<_>>(),
            HashSet::from([ids[0], ids[1]])
        );
    }

    #[test]
    fn invalidating_pending_jobs_preserves_cached_work_and_rejects_stale_requests() {
        let (mut state, main_thread_id, first_agent_id, second_agent_id) = populated_state();
        let jobs = vec![crate::multi_agents::AgentPendingJob {
            command: "background check".to_string(),
            started_at: 0,
            finished: false,
            wakes_owner: true,
        }];
        state.set_pending_jobs(first_agent_id, Some(jobs.clone()));
        state.set_pending_jobs(second_agent_id, Some(Vec::new()));
        let requests = [main_thread_id, first_agent_id, second_agent_id]
            .map(|thread_id| (thread_id, state.begin_pending_jobs_request(thread_id)));

        state.invalidate_pending_jobs();

        assert_eq!(state.pending_jobs(&first_agent_id), Some(jobs.as_slice()));
        assert_eq!(state.pending_jobs(&second_agent_id), None);
        assert_eq!(state.pending_jobs(&main_thread_id), None);
        for (thread_id, request) in requests {
            assert!(state.pending_work_unknown.contains(&thread_id));
            assert!(!state.pending_work_is_known_empty(&thread_id));
            assert!(!state.pending_jobs_request_matches(thread_id, request));
            assert_eq!(
                state
                    .picker_details(&thread_id)
                    .expect("tracked thread picker details")
                    .pending_jobs,
                None
            );
        }
    }

    #[test]
    fn upsert_preserves_first_seen_order() {
        let (mut state, main_thread_id, first_agent_id, second_agent_id) = populated_state();

        state.upsert(
            first_agent_id,
            Some("Robie".to_string()),
            Some("worker".to_string()),
            /*is_closed*/ true,
        );

        assert_eq!(
            state.ordered_thread_ids(),
            vec![main_thread_id, first_agent_id, second_agent_id]
        );
    }

    #[test]
    fn parent_owned_state_is_removed_with_thread_metadata() {
        let (mut state, _main_thread_id, first_agent_id, second_agent_id) = populated_state();

        state.mark_parent_owned(first_agent_id);
        assert!(state.is_parent_owned(first_agent_id));
        state.remove(first_agent_id);
        assert!(!state.is_parent_owned(first_agent_id));

        state.mark_parent_owned(second_agent_id);
        state.clear();
        assert!(!state.is_parent_owned(second_agent_id));
    }

    #[test]
    fn picker_refresh_rejects_responses_from_before_clear() {
        let mut state = AgentNavigationState::default();
        let thread_id = ThreadId::new();
        let stale_request = state
            .begin_picker_refresh(thread_id)
            .expect("first picker refresh");

        assert_eq!(state.begin_picker_refresh(thread_id), None);
        state.clear();
        let current_request = state
            .begin_picker_refresh(thread_id)
            .expect("refresh after session reset");

        assert!(
            state
                .finish_picker_refresh(thread_id, stale_request)
                .is_none()
        );
        assert!(
            state
                .finish_picker_refresh(thread_id, current_request)
                .is_some()
        );
    }

    #[test]
    fn adjacent_thread_id_wraps_in_spawn_order() {
        let (state, main_thread_id, first_agent_id, second_agent_id) = populated_state();

        assert_eq!(
            state.adjacent_thread_id(Some(second_agent_id), AgentNavigationDirection::Next),
            Some(main_thread_id)
        );
        assert_eq!(
            state.adjacent_thread_id(Some(second_agent_id), AgentNavigationDirection::Previous),
            Some(first_agent_id)
        );
        assert_eq!(
            state.adjacent_thread_id(Some(main_thread_id), AgentNavigationDirection::Previous),
            Some(second_agent_id)
        );

        let mut state = state;
        state.set_agent_path(first_agent_id, Some("/root/first".to_string()));
        state.set_picker_thread_visibility(first_agent_id, AgentPickerThreadVisibility::Hidden);
        assert!(
            state
                .ordered_path_backed_subagent_threads(Some(main_thread_id))
                .is_empty()
        );
    }

    #[test]
    fn picker_subtitle_mentions_shortcuts() {
        let previous: Span<'static> = previous_agent_shortcut().into();
        let next: Span<'static> = next_agent_shortcut().into();
        let subtitle = AgentNavigationState::picker_subtitle();

        assert!(subtitle.contains(previous.content.as_ref()));
        assert!(subtitle.contains(next.content.as_ref()));
    }

    #[test]
    fn active_agent_label_tracks_current_thread() {
        let (state, main_thread_id, first_agent_id, _) = populated_state();

        assert_eq!(
            state.active_agent_label(Some(first_agent_id), Some(main_thread_id)),
            Some("Robie [explorer]".to_string())
        );
        assert_eq!(
            state.active_agent_label(Some(main_thread_id), Some(main_thread_id)),
            Some("Main [default]".to_string())
        );
    }
}
