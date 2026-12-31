//! Root-scoped background refresh for the agent picker.

use super::agent_context_display::snapshot_summary;
use super::agent_navigation::AgentPickerThreadVisibility;
use super::agent_picker_pending::AgentPickerRowDetails;
use super::agent_picker_pending::idle_status_label;
use super::agent_picker_status::context_description;
use super::agent_picker_status::picker_status_label;
use super::sidebar_subagents::PendingLink;
use super::*;
use crate::app_event::AgentPickerThreadRefresh;
use crate::bottom_pane::SelectionDescriptionLayout;
use crate::bottom_pane::SelectionRowAction;
use crate::bottom_pane::SelectionRowDisplay;
use crate::bottom_pane::SelectionSearchActivation;
use crate::bottom_pane::row_action_hint_spans;
use crate::multi_agents::CollabHistoryCell;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadSourceKind;
use codex_app_server_protocol::ThreadSpawnEdgeStatus;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::ThreadTurnsListResponse;
use codex_app_server_protocol::TurnItemsView;
use futures::StreamExt;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

pub(super) const AGENT_PICKER_VIEW_ID: &str = "agent-picker";
const AGENT_PICKER_PAGE_SIZE: u32 = 100;
const AGENT_PICKER_MAX_THREADS: usize = 1_000;

impl ThreadView {
    fn refresh_collab_rows(&mut self, mut overlay: Option<&mut Overlay>) -> bool {
        let cells = &mut self.transcript_cells;
        let mut changed = false;
        for index in 0..cells.len() {
            let Some(updated) = cells[index]
                .as_any()
                .downcast_ref::<CollabHistoryCell>()
                .and_then(|cell| cell.refreshed(|id| self.chat_widget.collab_agent_metadata(id)))
            else {
                continue;
            };
            let replacement: Arc<dyn HistoryCell> = Arc::new(updated);
            let range = index..index + 1;
            self.transcript_view
                .replace_range(cells, range.clone(), &replacement);
            self.native_history
                .consolidate(&cells[range.clone()], &replacement);
            if let Some(Overlay::Transcript(overlay)) = overlay.as_deref_mut() {
                overlay.consolidate_cells(range, Arc::clone(&replacement));
            }
            cells[index] = replacement;
            changed = true;
        }
        changed
    }
}

impl App {
    pub(super) fn prepare_collab_history(
        &mut self,
        app_server: &AppServerSession,
        cell: &mut dyn HistoryCell,
    ) {
        let Some(cell) = cell.as_any_mut().downcast_mut::<CollabHistoryCell>() else {
            return;
        };
        // A refresh can finish between queuing and inserting a history cell.
        if let Some(updated) = cell.refreshed(|id| self.chat_widget.collab_agent_metadata(id)) {
            *cell = updated;
        }
        if !self.reconnect.offline
            && let Some(root) = self.root_thread_id()
            && cell.needs_names()
            && (self.initial_history_replay_buffer.is_some()
                || !self.agents_mut().queue_picker_refresh(root))
        {
            self.refresh_agent_picker_threads(app_server, root);
        }
    }

    pub(super) fn refresh_collab_history(&mut self) {
        let mut changed = false;
        let selected = self.thread_views.current_key();
        let metadata = Arc::clone(&self.chat_widget.collab_agent_metadata);
        for (key, view) in self
            .thread_views
            .iter_including_voice_mut(&mut self.background_voice)
        {
            if view.parked.is_some() && key != selected {
                continue;
            }
            if let (Some(selected), Some(key)) = (selected, key)
                && key.backend_id != selected.backend_id
            {
                continue;
            }
            view.chat_widget.collab_agent_metadata = Arc::clone(&metadata);
            changed |= view.refresh_collab_rows(self.overlay.as_mut().filter(|_| key == selected));
        }
        if changed {
            self.chat_widget.request_redraw();
        }
    }

    pub(super) fn refresh_agent_picker_threads(
        &mut self,
        app_server: &AppServerSession,
        root: ThreadId,
    ) {
        let Some(request_id) = self.agents_mut().begin_picker_refresh(root) else {
            return;
        };
        let status_revisions = self.agents().status_revision_snapshot();
        let key = app_server.backend_id().thread(root);
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = async {
                let mut refresh = AgentPickerThreadRefresh::default();
                for archived in [false, true] {
                    let mut cursor = None;
                    let mut seen_cursors = HashSet::new();
                    let mut listed = 0;
                    while listed < AGENT_PICKER_MAX_THREADS && seen_cursors.insert(cursor.clone()) {
                        let page = match request_handle
                            .request_typed::<ThreadListResponse>(ClientRequest::ThreadList {
                                request_id: RequestId::String(Uuid::new_v4().to_string()),
                                params: ThreadListParams {
                                    include_attached_threads: false,
                                    current_account_only: false,
                                    included_thread_ids: None,
                                    excluded_thread_ids: None,
                                    attached_to_thread_id: None,
                                    originators: None,
                                    cursor,
                                    limit: Some(AGENT_PICKER_PAGE_SIZE),
                                    sort_key: None,
                                    sort_direction: Some(SortDirection::Desc),
                                    model_providers: Some(vec![]),
                                    source_kinds: Some(vec![ThreadSourceKind::SubAgentThreadSpawn]),
                                    archived: Some(archived),
                                    section_id: None,
                                    project_id: None,
                                    cwd: None,
                                    use_state_db_only: true,
                                    search_term: None,
                                    parent_thread_id: None,
                                    ancestor_thread_id: Some(root.to_string()),
                                },
                            })
                            .await
                        {
                            Ok(page) => page,
                            Err(err) if !archived && listed == 0 => return Err(err.to_string()),
                            Err(err) => {
                                tracing::warn!(%err, archived, "incomplete agent picker refresh");
                                break;
                            }
                        };
                        let page_threads: Vec<_> = page
                            .data
                            .into_iter()
                            .take(AGENT_PICKER_MAX_THREADS - listed)
                            .collect();
                        listed += page_threads.len();
                        if archived {
                            for thread in page_threads {
                                if let Ok(id) = ThreadId::from_string(&thread.id) {
                                    refresh.archived_threads.insert(
                                        id,
                                        crate::multi_agents::AgentMetadata {
                                            agent_nickname: thread.agent_nickname,
                                            agent_role: thread.agent_role,
                                        },
                                    );
                                }
                            }
                        } else {
                            refresh.threads.extend(page_threads);
                        }
                        let Some(next_cursor) = page.next_cursor else {
                            break;
                        };
                        cursor = Some(next_cursor);
                    }
                }
                refresh.threads.reverse();
                Ok(refresh)
            }
            .await;

            app_event_tx.send(AppEvent::AgentPickerThreadsLoaded {
                root: key,
                request_id,
                status_revisions,
                result,
            });
        });
    }

    /// Closes unloaded descendants the backend did not list, or could not be asked about, as
    /// before lifecycle data: with no spawn edge saying otherwise, an unload is a close.
    /// Listed ones whose status changed mid-request wait for the next refresh.
    fn close_unconfirmed_unloads(&mut self, returned: &HashSet<ThreadId>) {
        let unconfirmed = self
            .agents()
            .unload_checks
            .iter()
            .copied()
            .filter(|thread_id| {
                !returned.contains(thread_id) && self.owning_side_thread_id(*thread_id).is_none()
            })
            .collect::<Vec<_>>();
        for thread_id in unconfirmed {
            self.agents_mut().unload_checks.remove(&thread_id);
            self.mark_agent_picker_thread_closed(thread_id);
        }
    }

    pub(super) fn refresh_agent_picker_previews(
        &mut self,
        app_server: &AppServerSession,
        root: ThreadId,
        thread_ids: Vec<ThreadId>,
    ) {
        if self.root_thread_id() != Some(root) {
            return;
        }
        let generation = self.agents_mut().begin_picker_preview_generation(root);
        let mut candidate_count = 0;
        let mut requests = Vec::new();
        for thread_id in thread_ids {
            if thread_id == root
                || self.threads.side_threads.contains_key(&thread_id)
                || self.agents().get(&thread_id).is_none()
            {
                continue;
            }
            if candidate_count >= AGENT_PICKER_MAX_THREADS {
                break;
            }
            candidate_count += 1;
            if let Some(revision) = self.agents_mut().begin_preview_backfill(thread_id) {
                requests.push((thread_id, revision));
            }
        }
        if requests.is_empty() {
            return;
        }

        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        let semaphore = Arc::clone(&self.agents().picker_state.preview_backfill_semaphore);
        tokio::spawn(async move {
            let results =
                futures::stream::iter(requests.into_iter().map(|(thread_id, revision)| {
                    let request_handle = request_handle.clone();
                    let semaphore = Arc::clone(&semaphore);
                    async move {
                        let result = match semaphore.acquire_owned().await {
                            Ok(_permit) => request_handle
                                .request_typed::<ThreadTurnsListResponse>(
                                    ClientRequest::ThreadTurnsList {
                                        request_id: RequestId::String(Uuid::new_v4().to_string()),
                                        params: ThreadTurnsListParams {
                                            thread_id: thread_id.to_string(),
                                            cursor: None,
                                            limit: Some(/*value*/ 20),
                                            sort_direction: Some(SortDirection::Desc),
                                            items_view: Some(TurnItemsView::Full),
                                            defer_images: false,
                                        },
                                    },
                                )
                                .await
                                .map(|response| {
                                    let turns = response
                                        .data
                                        .into_iter()
                                        .map(|turn| turn.turn)
                                        .collect::<Vec<_>>();
                                    super::agent_picker_status::latest_completed_response_preview(
                                        &turns,
                                    )
                                })
                                .map_err(|error| error.to_string()),
                            Err(_) => Err("agent preview request limit closed".to_string()),
                        };
                        (thread_id, revision, result)
                    }
                }))
                .buffer_unordered(16)
                .collect::<Vec<_>>()
                .await;
            app_event_tx.send(AppEvent::AgentPickerPreviewsLoaded {
                primary_thread_id: root,
                generation,
                results,
            });
        });
    }

    pub(super) fn apply_agent_picker_thread_refresh(
        &mut self,
        app_server: &AppServerSession,
        root: ThreadId,
        request_id: Uuid,
        status_revisions: HashMap<ThreadId, u64>,
        result: Result<AgentPickerThreadRefresh, String>,
    ) -> Option<PendingLink> {
        let completion = self.agents_mut().finish_picker_refresh(root, request_id)?;
        let pending_link = self
            .threads
            .sidebars
            .get_mut(&Some(root))
            .and_then(|pane| pane.agents.pending_link.take());
        if self.root_thread_id() != Some(root) {
            return None;
        }
        let (refresh, refresh_ok) = match result {
            Ok(refresh) => (refresh, true),
            Err(err) => {
                tracing::warn!(%err, "failed to refresh agent picker descendants");
                (AgentPickerThreadRefresh::default(), false)
            }
        };
        let returned = refresh
            .threads
            .iter()
            .filter_map(|thread| ThreadId::from_string(&thread.id).ok())
            .collect::<HashSet<_>>();
        let mut confirmed_unloads = Vec::new();
        let owner = app_server.backend_id();
        for thread in refresh.threads {
            let Ok(thread_id) = ThreadId::from_string(&thread.id) else {
                continue;
            };
            if self.claim_thread_owner(owner.thread(thread_id)).is_err() {
                continue;
            }
            let sidebar_agent = self.confirm_sidebar_agent(root, thread_id);
            if !completion.visibility_changed_threads.contains(&thread_id) {
                self.update_agent_picker_thread_visibility(
                    thread_id,
                    AgentPickerThreadVisibility::Visible,
                );
            }
            let live = self
                .threads
                .thread_event_channels
                .get(&thread_id)
                .is_some_and(|channel| channel.attachment() == ThreadEventAttachment::Live);
            let previous = self.agents().get(&thread_id);
            let is_running = matches!(thread.status, ThreadStatus::Active { .. });
            let status_unchanged = self
                .agents()
                .status_revision_matches(thread_id, &status_revisions);
            let update_liveness = status_unchanged && (previous.is_none() || !is_running);
            // The backend reports lifecycle from the agent tree's spawn edges: an idle child
            // that was unloaded is still open. Older servers omit it, so fall back to load state.
            let edge_status = thread
                .extra
                .as_ref()
                .and_then(|extra| extra.spawn_edge_status);
            let is_closed = match edge_status {
                // Closing is permanent, so a closed edge outranks newer local state.
                Some(ThreadSpawnEdgeStatus::Closed) => true,
                // A local close or reopen since this request started is newer than "open".
                Some(ThreadSpawnEdgeStatus::Open) if status_unchanged => false,
                None if status_unchanged => {
                    !live && matches!(thread.status, ThreadStatus::NotLoaded)
                }
                Some(ThreadSpawnEdgeStatus::Open) | None => {
                    previous.is_some_and(|entry| entry.is_closed)
                }
            };
            if status_unchanged {
                confirmed_unloads.push(thread_id);
            }
            if edge_status.is_none()
                && !is_closed
                && let Some(closed) = previous.filter(|entry| entry.is_closed)
            {
                // The child may have closed while discovery was in flight. Its name is
                // still useful, even though the list cannot reopen it.
                if closed.agent_nickname.is_none() && thread.agent_nickname.is_some() {
                    let role = closed.agent_role.clone().or(thread.agent_role);
                    self.upsert_agent_picker_thread(
                        thread_id,
                        thread.agent_nickname,
                        role,
                        /*is_closed*/ true,
                    );
                }
                // An idle-evicted child reloads under the same id when it gets a follow-up.
                if status_unchanged && is_running {
                    self.agents_mut().mark_running(thread_id);
                }
                continue;
            }
            let agent_path = crate::app_server_session::source_agent_path(&thread.source);
            let agent_nickname = thread
                .agent_nickname
                .or_else(|| previous.and_then(|entry| entry.agent_nickname.clone()));
            let agent_role = thread
                .agent_role
                .or_else(|| previous.and_then(|entry| entry.agent_role.clone()));
            if thread.can_accept_direct_input == Some(false) {
                self.agents_mut().mark_parent_owned(thread_id);
            }
            if !self.threads.side_threads.contains_key(&thread_id) {
                let parent_thread_id =
                    super::loaded_threads::thread_spawn_parent_thread_id(&thread.source)
                        .or_else(|| {
                            thread
                                .parent_thread_id
                                .as_deref()
                                .and_then(|id| ThreadId::from_string(id).ok())
                        })
                        .unwrap_or(root);
                self.agents_mut()
                    .set_parent_thread(thread_id, parent_thread_id);
            }
            self.upsert_agent_picker_thread(thread_id, agent_nickname, agent_role, is_closed);
            self.agents_mut().set_agent_path(thread_id, agent_path);
            if status_unchanged {
                if matches!(thread.status, ThreadStatus::SystemError) {
                    self.agents_mut()
                        .set_error_from_discovery(thread_id, /*is_error*/ true);
                } else if is_running {
                    self.agents_mut()
                        .set_error_from_discovery(thread_id, /*is_error*/ false);
                }
            }
            if !live && update_liveness {
                self.agents_mut()
                    .set_running_from_discovery(thread_id, is_running);
            } else if status_unchanged && is_running {
                // Liveness stays with live events, but a running child is never hidden.
                self.agents_mut().restore_dismissed_thread(thread_id);
            }
            if sidebar_agent && !live {
                self.seed_discovered_sidebar_agent(root, thread_id, &thread.status);
            }
        }

        for (thread_id, metadata) in refresh.archived_threads {
            if self.claim_thread_owner(owner.thread(thread_id)).is_err() {
                continue;
            }
            // Archived children can label old rows without joining the picker.
            if metadata.agent_nickname.is_some()
                && self
                    .chat_widget
                    .collab_agent_metadata(thread_id)
                    .agent_nickname
                    .is_none()
            {
                self.chat_widget.set_collab_agent_metadata(
                    thread_id,
                    metadata.agent_nickname,
                    metadata.agent_role,
                );
            }
            if !completion.visibility_changed_threads.contains(&thread_id) {
                self.update_agent_picker_thread_visibility(
                    thread_id,
                    AgentPickerThreadVisibility::Hidden,
                );
            }
        }
        for thread_id in confirmed_unloads {
            self.agents_mut().unload_checks.remove(&thread_id);
        }
        self.close_unconfirmed_unloads(&returned);
        self.agents_mut().prune_untracked_picker_exclusions();

        self.refresh_collab_history();
        let mut pending_link = pending_link.filter(|link| link.backend == app_server.backend_id());
        if completion.follow_up_requested {
            if pending_link
                .as_ref()
                .is_some_and(|link| !self.is_confirmed_sidebar_agent(root, link.agent))
                && let Some(pane) = self.threads.sidebars.get_mut(&Some(root))
            {
                pane.agents.pending_link = pending_link.take();
            }
            self.refresh_agent_picker_threads(app_server, root);
        }
        let scope_root = self.current_conversation_root_thread_id();
        let scoped_thread_ids = self
            .agents()
            .tracked_thread_ids_matching(|id| self.thread_in_conversation_scope(id, scope_root));
        if refresh_ok {
            self.refresh_agent_picker_pending_jobs(app_server, root, scoped_thread_ids.clone());
        }

        // Also syncs the active agent label and pending approvals before updating rows.
        if self.refresh_agent_picker()
            && refresh_ok
            && self.chat_widget.active_view_id() == Some(AGENT_PICKER_VIEW_ID)
        {
            self.refresh_agent_picker_previews(app_server, root, scoped_thread_ids);
        }
        self.chat_widget.request_redraw();
        pending_link.filter(|link| self.is_confirmed_sidebar_agent(root, link.agent))
    }

    pub(super) fn apply_agent_picker_previews(
        &mut self,
        root: ThreadId,
        generation: Uuid,
        results: Vec<(ThreadId, u64, Result<Option<String>, String>)>,
    ) {
        if self.root_thread_id() != Some(root)
            || !self
                .agents()
                .picker_state
                .preview_generation_matches(root, generation)
        {
            return;
        }

        for (thread_id, revision, mut result) in results {
            if let Err(error) = &result {
                if error.contains("ephemeral")
                    || error.contains("unavailable before first user message")
                    || error.contains("thread/turns/list is unavailable")
                {
                    result = Ok(None);
                } else {
                    tracing::warn!(%error, %thread_id, "failed to load subagent response preview");
                }
            }
            self.agents_mut()
                .finish_preview_backfill(root, generation, thread_id, revision, result);
        }
        self.update_agent_picker_rows_if_present();
    }

    pub(super) fn agent_picker_selection_view_params(
        &self,
        selected: Option<usize>,
    ) -> SelectionViewParams {
        let mut initial_selected_idx = selected;
        let scope_root = self.current_conversation_root_thread_id();
        let pending_thread = self
            .agents()
            .pending_approval_threads_matching(|id| {
                self.thread_in_conversation_scope(id, scope_root)
            })
            .next();
        let items = self.agent_picker_selection_items(|idx, thread_id| {
            if initial_selected_idx.is_none()
                && pending_thread.or(self.active_thread_id()) == Some(thread_id)
            {
                initial_selected_idx = Some(idx);
            }
        });

        SelectionViewParams {
            view_id: Some(AGENT_PICKER_VIEW_ID),
            keymap_context: Some(crate::keymap::KeymapContext::Subagents),
            title: Some("Subagents".to_string()),
            subtitle: Some(AgentNavigationState::picker_subtitle()),
            footer_hint: Some(agent_picker_hint(&self.keymap.list, &[])),
            key_actions: vec![
                crate::bottom_pane::SelectionViewAction {
                    keys: vec![crate::key_hint::plain(KeyCode::Char('q'))],
                    action: Box::new(|tx| tx.send(AppEvent::DismissInactiveSubagents)),
                },
                crate::bottom_pane::SelectionViewAction {
                    keys: vec![crate::key_hint::plain(KeyCode::Char('c'))],
                    action: Box::new(|tx| tx.send(AppEvent::CloseIdleSubagents)),
                },
            ],
            items,
            initial_selected_idx,
            is_searchable: true,
            search_activation: SelectionSearchActivation::Slash,
            row_display: SelectionRowDisplay::SingleLine,
            search_placeholder: Some("Search subagents".to_string()),
            description_layout: SelectionDescriptionLayout::Columns,
            ..SelectionViewParams::picker()
        }
    }

    fn agent_picker_selection_items(
        &self,
        mut on_row: impl FnMut(usize, ThreadId),
    ) -> Vec<SelectionItem> {
        let scope_root = self.current_conversation_root_thread_id();
        let mut threads = self
            .agents()
            .visible_threads_matching(|id| self.thread_in_conversation_scope(id, scope_root));
        if let Some(primary_idx) = threads.iter().position(|(id, _)| scope_root == Some(*id)) {
            let primary = threads.remove(primary_idx);
            threads.insert(/*index*/ 0, primary);
        }
        threads.sort_by_key(|(id, _)| {
            (
                scope_root != Some(*id),
                !self.agents().pending_approvals.contains(id),
            )
        });
        threads
            .into_iter()
            .enumerate()
            .map(|(idx, (thread_id, entry))| {
                on_row(idx, thread_id);
                let id = thread_id;
                let is_primary = scope_root == Some(thread_id);
                let name = if is_primary && self.threads.side_threads.contains_key(&thread_id) {
                    if entry.agent_nickname.is_some() || entry.agent_role.is_some() {
                        agent_picker_row_name(thread_id, entry, /*is_primary*/ false)
                    } else {
                        "Side".to_string()
                    }
                } else {
                    agent_picker_row_name(thread_id, entry, is_primary)
                };
                let name = if self.agents().pending_approvals.contains(&thread_id) {
                    format!("{name} (needs approval)")
                } else {
                    name
                };
                let details = self.agents().picker_details(&thread_id);
                let is_error = details.is_some_and(|details| details.is_error);
                let status = picker_status_label(entry.is_closed, entry.is_running, is_error);
                let pending_jobs = self.agents().pending_jobs(&thread_id);
                let wrap_up_state = details.and_then(|details| details.wrap_up_state);
                let status_label = if !entry.is_closed && entry.is_running {
                    match wrap_up_state {
                        Some(crate::multi_agents::AgentWrapUpState::Pending) => {
                            "wrap-up sending".to_string()
                        }
                        Some(crate::multi_agents::AgentWrapUpState::Queued) => {
                            "wrap-up queued".to_string()
                        }
                        None => status.to_string(),
                    }
                } else if !entry.is_closed
                    && !entry.is_running
                    && (status == "idle" || pending_jobs.is_some_and(|jobs| !jobs.is_empty()))
                {
                    idle_status_label(pending_jobs)
                } else {
                    status.to_string()
                };
                let context_snapshot =
                    details.and_then(|details| details.context_snapshot.as_ref());
                let row_details = AgentPickerRowDetails {
                    context: context_snapshot.cloned(),
                    jobs: pending_jobs.map(<[_]>::to_vec).unwrap_or_default(),
                };
                let mut description = vec![match context_snapshot {
                    Some(snapshot) => snapshot_summary(snapshot),
                    None => context_description(
                        details.and_then(|details| details.context_usage.as_ref()),
                    ),
                }];
                if status == "idle"
                    && let Some(preview) =
                        details.and_then(|details| details.response_preview.as_ref())
                {
                    description.push(preview.clone());
                }
                let uuid = thread_id.to_string();
                let mut row_actions = Vec::new();
                if !is_primary {
                    let can_stop = entry.is_running && !entry.is_closed;
                    if !self.keymap.subagents.stop_cooperative.is_empty() {
                        row_actions.push(SelectionRowAction {
                            id: "stop_cooperative",
                            keys: self.keymap.subagents.stop_cooperative.clone(),
                            hint: can_stop
                                .then(|| {
                                    self.keymap.subagents.primary_hint(
                                        "stop_cooperative",
                                        &self.keymap.subagents.stop_cooperative,
                                    )
                                })
                                .flatten(),
                            label: "wrap up",
                            action: can_stop.then(|| {
                                Box::new(move |tx: &AppEventSender| {
                                    tx.send(AppEvent::CooperativeStopAgentThread(id));
                                })
                                    as crate::bottom_pane::SelectionAction
                            }),
                            disabled_hint: None,
                            dismiss_on_trigger: false,
                        });
                    }
                    if !self.keymap.subagents.stop.is_empty() {
                        row_actions.push(SelectionRowAction {
                            id: "stop",
                            keys: self.keymap.subagents.stop.clone(),
                            hint: can_stop
                                .then(|| {
                                    self.keymap
                                        .subagents
                                        .primary_hint("stop", &self.keymap.subagents.stop)
                                })
                                .flatten(),
                            label: "stop",
                            action: can_stop.then(|| {
                                Box::new(move |tx: &AppEventSender| {
                                    tx.send(AppEvent::StopAgentThread(id));
                                })
                                    as crate::bottom_pane::SelectionAction
                            }),
                            disabled_hint: None,
                            dismiss_on_trigger: false,
                        });
                    }
                    let can_maintain = !entry.is_closed;
                    if !self.keymap.subagents.compact.is_empty() {
                        row_actions.push(SelectionRowAction {
                            id: "compact",
                            keys: self.keymap.subagents.compact.clone(),
                            hint: can_maintain
                                .then(|| {
                                    self.keymap
                                        .subagents
                                        .primary_hint("compact", &self.keymap.subagents.compact)
                                })
                                .flatten(),
                            label: "compact",
                            action: can_maintain.then(|| {
                                Box::new(move |tx: &AppEventSender| {
                                    tx.send(AppEvent::CompactAgentThread(id));
                                })
                                    as crate::bottom_pane::SelectionAction
                            }),
                            disabled_hint: None,
                            dismiss_on_trigger: false,
                        });
                    }
                    if !self.keymap.subagents.shake.is_empty() {
                        row_actions.push(SelectionRowAction {
                            id: "shake",
                            keys: self.keymap.subagents.shake.clone(),
                            hint: can_maintain
                                .then(|| {
                                    self.keymap
                                        .subagents
                                        .primary_hint("shake", &self.keymap.subagents.shake)
                                })
                                .flatten(),
                            label: "shake",
                            action: can_maintain.then(|| {
                                Box::new(move |tx: &AppEventSender| {
                                    tx.send(AppEvent::ShakeAgentThread(id));
                                })
                                    as crate::bottom_pane::SelectionAction
                            }),
                            disabled_hint: None,
                            dismiss_on_trigger: false,
                        });
                    }
                    if !self.keymap.subagents.close.is_empty() {
                        row_actions.push(SelectionRowAction {
                            id: "close",
                            keys: self.keymap.subagents.close.clone(),
                            hint: self
                                .keymap
                                .subagents
                                .primary_hint("close", &self.keymap.subagents.close),
                            label: "close agent",
                            action: Some(Box::new(move |tx| {
                                tx.send(AppEvent::CloseAgentThread(id));
                            })),
                            disabled_hint: None,
                            dismiss_on_trigger: true,
                        });
                    }
                }
                let footer_hint = Some(agent_picker_hint(&self.keymap.list, &row_actions));
                SelectionItem {
                    selection_key: Some(uuid.clone()),
                    name: name.clone(),
                    name_prefix_spans: agent_picker_status_dot_spans(entry.is_closed, is_error),
                    description: Some(description.join(" · ")),
                    details: (row_details.context.is_some() || !row_details.jobs.is_empty()).then(
                        || Box::<dyn crate::render::renderable::Renderable>::from(row_details),
                    ),
                    category_tag: Some(status_label),
                    is_current: self.active_thread_id() == Some(thread_id),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::SelectAgentThread(id));
                    })],
                    row_actions,
                    footer_hint,
                    dismiss_on_select: true,
                    search_value: Some(format!("{name} {uuid}")),
                    ..Default::default()
                }
            })
            .collect()
    }

    pub(super) fn update_agent_picker_rows_if_present(&mut self) -> bool {
        self.sync_active_subagents();
        let items = self.agent_picker_selection_items(|_, _| {});
        self.chat_widget
            .update_selection_items_if_present(AGENT_PICKER_VIEW_ID, items)
    }

    pub(super) fn cache_agent_picker_notification(
        &mut self,
        thread_id: ThreadId,
        notification: &ServerNotification,
    ) {
        if self.agents().get(&thread_id).is_none() {
            return;
        };
        match notification {
            ServerNotification::ThreadPendingCompletionsChanged(_) => {
                self.agents_mut().set_pending_jobs(thread_id, None);
                self.app_event_tx
                    .send(AppEvent::AgentPickerPendingJobsNeeded(thread_id));
            }
            ServerNotification::TurnStarted(_) => {
                self.agents_mut().set_error(thread_id, /*is_error*/ false);
                self.agents_mut().set_wrap_up_state(thread_id, None);
                // A turn consumes delivered results; relist once it ends.
                self.agents_mut().set_pending_jobs(thread_id, /*jobs*/ None);
            }
            ServerNotification::TurnCompleted(completed) => {
                self.agents_mut().set_wrap_up_state(thread_id, None);
                if let Some(snapshot) = &completed.context_usage {
                    self.agents_mut()
                        .set_context_snapshot(thread_id, snapshot.clone());
                }
                self.agents_mut().set_error(
                    thread_id,
                    matches!(completed.turn.status, TurnStatus::Failed),
                );
                if self.root_thread_id().is_some() {
                    self.app_event_tx
                        .send(AppEvent::AgentPickerPendingJobsNeeded(thread_id));
                }
                let should_backfill = self.agents_mut().note_completed_preview_turn(
                    thread_id,
                    &completed.turn.id,
                    super::agent_picker_status::response_preview_for_turn(&completed.turn),
                );
                if should_backfill
                    && self.root_thread_id().is_some()
                    && self.chat_widget.active_view_id() == Some(AGENT_PICKER_VIEW_ID)
                {
                    self.app_event_tx
                        .send(AppEvent::AgentPickerPreviewNeeded(thread_id));
                }
            }
            ServerNotification::Error(error) if !error.will_retry => {
                self.agents_mut().set_error(thread_id, /*is_error*/ true);
            }
            ServerNotification::ThreadClosed(_) => {
                self.agents_mut().set_error(thread_id, /*is_error*/ false);
            }
            ServerNotification::ThreadStatusChanged(status) => match &status.status {
                ThreadStatus::Active { .. } => self.agents_mut().mark_running(thread_id),
                ThreadStatus::Idle => self.agents_mut().mark_stopped(thread_id),
                ThreadStatus::SystemError => {
                    self.agents_mut().mark_stopped(thread_id);
                    self.agents_mut().set_error(thread_id, /*is_error*/ true);
                }
                ThreadStatus::NotLoaded
                    if !self
                        .threads
                        .thread_event_channels
                        .get(&thread_id)
                        .is_some_and(|channel| {
                            channel.attachment() == ThreadEventAttachment::Live
                        }) =>
                {
                    // Idle children are unloaded but stay open; a close also unloads them.
                    // Only the backend's spawn edges tell the two apart, so re-read them.
                    self.agents_mut().note_unloaded(thread_id);
                    self.app_event_tx.send(AppEvent::RefreshAgentPickerThreads);
                }
                ThreadStatus::NotLoaded => {}
            },
            ServerNotification::ThreadTokenUsageUpdated(usage) => {
                if let Some(snapshot) = &usage.context_usage {
                    self.agents_mut()
                        .set_context_snapshot(thread_id, snapshot.clone());
                }
                let context_usage = (usage.token_usage.last.total_tokens >= 0).then_some(
                    crate::multi_agents::AgentPickerContextUsage {
                        last_tokens: usage.token_usage.last.total_tokens,
                        model_context_window: usage
                            .token_usage
                            .model_context_window
                            .filter(|window| *window > 0),
                    },
                );
                self.agents_mut()
                    .set_context_usage(thread_id, context_usage);
            }
            ServerNotification::ThreadReverted(_) => {
                self.agents_mut().clear_picker_details(thread_id);
                self.agents_mut().set_error(thread_id, /*is_error*/ false);
            }
            _ => {}
        }
    }
    /// Refresh approval notices and picker rows from the same navigation state.
    pub(super) fn refresh_agent_picker(&mut self) -> bool {
        self.sync_active_agent_label();
        let pending = self
            .agents()
            .pending_approval_threads()
            .map(|id| self.thread_label(id))
            .collect();
        self.chat_widget.set_pending_thread_approvals(pending);
        self.update_agent_picker_rows_if_present()
    }
}

/// Row label: the agent path, else nickname and role, else a short thread ID suffix.
pub(super) fn agent_picker_row_name(
    thread_id: ThreadId,
    entry: &crate::multi_agents::AgentPickerThreadEntry,
    is_primary: bool,
) -> String {
    let non_empty = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    };
    if !is_primary && let Some(agent_path) = non_empty(&entry.agent_path) {
        return agent_path;
    }
    if !is_primary
        && non_empty(&entry.agent_nickname).is_none()
        && non_empty(&entry.agent_role).is_none()
    {
        let uuid = thread_id.to_string();
        return format!("Agent {}", &uuid[uuid.len() - 8..]);
    }
    format_agent_picker_item_name(
        entry.agent_nickname.as_deref(),
        entry.agent_role.as_deref(),
        is_primary,
    )
}

fn agent_picker_hint(
    list_keymap: &crate::keymap::ListKeymap,
    row_actions: &[SelectionRowAction],
) -> ratatui::text::Line<'static> {
    let accept = list_keymap
        .primary_hint(crate::keymap::ListAction::Accept)
        .unwrap_or_else(|| crate::key_hint::plain(KeyCode::Enter).into());
    let cancel = list_keymap
        .primary_hint(crate::keymap::ListAction::Cancel)
        .unwrap_or_else(|| crate::key_hint::plain(KeyCode::Esc).into());
    let mut spans: Vec<ratatui::text::Span<'static>> = vec![
        accept.into(),
        " select · ".into(),
        crate::key_hint::plain(KeyCode::Char('/')).into(),
        " search · ".into(),
    ];
    let action_spans = row_action_hint_spans(row_actions);
    if !action_spans.is_empty() {
        spans.extend(action_spans);
        spans.push(" · ".into());
    }
    spans.extend([
        crate::key_hint::plain(KeyCode::Char('c')).into(),
        " close idle · ".into(),
        crate::key_hint::plain(KeyCode::Char('q')).into(),
        " hide inactive locally · ".into(),
        cancel.into(),
        " back".into(),
    ]);
    spans.into()
}
