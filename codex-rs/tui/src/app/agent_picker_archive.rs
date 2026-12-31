//! Archive visibility follows backend lifecycle notifications and descendant discovery.
//! Archived subagents are closed by the backend, so the TUI also records them as closed.
use super::agent_navigation::AgentPickerThreadVisibility;
use super::agent_picker::AGENT_PICKER_VIEW_ID;
use super::app_server_event_targets::ServerNotificationThreadTarget;
use super::app_server_event_targets::server_notification_thread_target;
use super::*;

pub(super) const AGENT_PICKER_CLOSE_CONFIRM_VIEW_ID: &str = "agent-picker-close-confirm";
pub(super) const AGENT_PICKER_SHAKE_CONFIRM_VIEW_ID: &str = "agent-picker-shake-confirm";
pub(crate) const COOPERATIVE_STOP_MESSAGE: &str =
    "Please finish your current step, summarize your findings and current state, and stop.";

impl App {
    fn refresh_agent_picker_threads_for_scope(
        &mut self,
        app_server: &AppServerSession,
        scope_root: ThreadId,
    ) {
        if self.root_thread_id() == Some(scope_root)
            && !self.agents_mut().queue_picker_refresh(scope_root)
        {
            self.refresh_agent_picker_threads(app_server, scope_root);
        }
    }

    pub(super) fn cooperative_stop_agent_picker_thread(
        &mut self,
        app_server: &AppServerSession,
        thread_id: ThreadId,
    ) {
        let Some(scope_root) = self.current_conversation_root_thread_id() else {
            return;
        };
        if thread_id == scope_root
            || !self.thread_in_conversation_scope(thread_id, Some(scope_root))
        {
            return;
        }
        let label = self.thread_label(thread_id);
        let Some(entry) = self.agents().get(&thread_id) else {
            self.chat_widget.add_info_message(
                "Selected subagent is no longer available.".to_string(),
                /*hint*/ None,
            );
            return;
        };
        if entry.is_closed {
            self.chat_widget
                .add_info_message(format!("{label} is already closed."), /*hint*/ None);
            return;
        }
        if !entry.is_running {
            self.chat_widget.add_info_message(
                format!("{label} is already idle (no active work to wrap up)."),
                /*hint*/ None,
            );
            return;
        }
        match self.agents().wrap_up_state(&thread_id) {
            Some(crate::multi_agents::AgentWrapUpState::Pending) => {
                self.chat_widget.add_info_message(
                    format!("Wrap-up request for {label} is already in flight."),
                    /*hint*/ None,
                );
                return;
            }
            Some(crate::multi_agents::AgentWrapUpState::Queued) => {
                self.chat_widget.add_info_message(
                    format!(
                        "Wrap-up request already queued for {label}; use hard stop to interrupt immediately."
                    ),
                    /*hint*/ None,
                );
                return;
            }
            None => {}
        }

        self.agents_mut().set_wrap_up_state(
            thread_id,
            Some(crate::multi_agents::AgentWrapUpState::Pending),
        );
        self.update_agent_picker_rows_if_present();

        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = request_handle
                .request_typed::<codex_app_server_protocol::ThreadAgentMessageSendResponse>(
                    ClientRequest::ThreadAgentMessageSend {
                        request_id: codex_app_server_protocol::RequestId::String(
                            Uuid::new_v4().to_string(),
                        ),
                        params: codex_app_server_protocol::ThreadAgentMessageSendParams {
                            thread_id: thread_id.to_string(),
                            message: COOPERATIVE_STOP_MESSAGE.to_string(),
                        },
                    },
                )
                .await
                .map_err(|error| error.to_string());
            app_event_tx.send(AppEvent::CooperativeStopAgentThreadFinished {
                scope_root,
                thread_id,
                result,
            });
        });
    }

    pub(super) fn finish_cooperative_stop_agent_picker_thread(
        &mut self,
        app_server: &AppServerSession,
        scope_root: ThreadId,
        thread_id: ThreadId,
        result: std::result::Result<
            codex_app_server_protocol::ThreadAgentMessageSendResponse,
            String,
        >,
    ) {
        let label = self.thread_label(thread_id);
        let in_scope = self.current_conversation_root_thread_id() == Some(scope_root);
        let was_pending = self.agents().wrap_up_state(&thread_id)
            == Some(crate::multi_agents::AgentWrapUpState::Pending);
        let still_pending_running = was_pending
            && self
                .agents()
                .get(&thread_id)
                .is_some_and(|entry| entry.is_running && !entry.is_closed);
        match result {
            Ok(response) => match response.status {
                codex_app_server_protocol::ThreadAgentMessageSendStatus::Queued => {
                    if still_pending_running {
                        self.agents_mut().set_wrap_up_state(
                            thread_id,
                            Some(crate::multi_agents::AgentWrapUpState::Queued),
                        );
                        self.update_agent_picker_rows_if_present();
                        if in_scope {
                            self.chat_widget.add_info_message(
                                format!(
                                    "Wrap-up request queued for {label} (accepted into queue; waiting for agent to finish)."
                                ),
                                /*hint*/ None,
                            );
                        }
                    } else if was_pending {
                        self.agents_mut().set_wrap_up_state(thread_id, None);
                        self.update_agent_picker_rows_if_present();
                    }
                }
                codex_app_server_protocol::ThreadAgentMessageSendStatus::AlreadyIdle => {
                    if was_pending {
                        self.agents_mut().mark_stopped(thread_id);
                        self.update_agent_picker_rows_if_present();
                    }
                    if in_scope && was_pending {
                        self.chat_widget.add_info_message(
                            format!("{label} is already idle (no active work to wrap up)."),
                            /*hint*/ None,
                        );
                    }
                    self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
                }
                codex_app_server_protocol::ThreadAgentMessageSendStatus::Closed => {
                    self.mark_agent_picker_thread_closed(thread_id);
                    self.update_agent_picker_rows_if_present();
                    if in_scope {
                        self.chat_widget.add_info_message(
                            format!("{label} is already closed."),
                            /*hint*/ None,
                        );
                    }
                    self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
                }
            },
            Err(error) => {
                if was_pending {
                    self.agents_mut().set_wrap_up_state(thread_id, None);
                    self.update_agent_picker_rows_if_present();
                }
                if in_scope {
                    self.chat_widget
                        .add_error_message(format!("Failed to ask {label} to wrap up: {error}"));
                }
                self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
            }
        }
    }

    pub(super) async fn stop_agent_picker_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        let Some(scope_root) = self.current_conversation_root_thread_id() else {
            return;
        };
        if thread_id == scope_root
            || !self.thread_in_conversation_scope(thread_id, Some(scope_root))
        {
            return;
        }
        let label = self.thread_label(thread_id);
        let Some(entry) = self.agents().get(&thread_id) else {
            self.chat_widget.add_info_message(
                "Selected subagent is no longer available.".to_string(),
                /*hint*/ None,
            );
            return;
        };
        if entry.is_closed {
            self.chat_widget
                .add_info_message(format!("{label} is already closed."), /*hint*/ None);
            return;
        }
        if !entry.is_running {
            self.chat_widget.add_info_message(
                format!("{label} has no active turn to stop."),
                /*hint*/ None,
            );
            return;
        }
        let active_turn_id = if let Some(turn_id) = self.active_turn_id_for_thread(thread_id).await
        {
            Some(turn_id)
        } else {
            let thread = match app_server
                .thread_read(thread_id, /*include_turns*/ false)
                .await
            {
                Ok(thread) => thread,
                Err(error) => {
                    self.chat_widget
                        .add_error_message(format!("Failed to stop {label}: {error:#}"));
                    self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
                    return;
                }
            };
            if !matches!(
                thread.status,
                codex_app_server_protocol::ThreadStatus::Active { .. }
            ) {
                None
            } else {
                match self
                    .find_active_turn_id_in_thread_history(
                        app_server,
                        thread_id,
                        thread.history_mode,
                    )
                    .await
                {
                    Ok(turn_id) => turn_id,
                    Err(error) => {
                        self.chat_widget
                            .add_error_message(format!("Failed to stop {label}: {error:#}"));
                        self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
                        return;
                    }
                }
            }
        };
        let Some(turn_id) = active_turn_id else {
            // The turn completed before the interrupt ran; reconcile stale running state
            // without interrupting any other turn.
            self.agents_mut().mark_stopped(thread_id);
            self.update_agent_picker_rows_if_present();
            self.chat_widget.add_info_message(
                format!("{label} has no active turn to stop."),
                /*hint*/ None,
            );
            self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
            return;
        };
        if let Err(error) = app_server.turn_interrupt(thread_id, turn_id).await {
            self.chat_widget
                .add_error_message(format!("Failed to stop {label}: {error:#}"));
            self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
        }
    }

    pub(super) async fn compact_agent_picker_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        let Some(scope_root) = self.current_conversation_root_thread_id() else {
            return;
        };
        if thread_id == scope_root
            || !self.thread_in_conversation_scope(thread_id, Some(scope_root))
        {
            return;
        }
        let label = self.thread_label(thread_id);
        let Some(entry) = self.agents().get(&thread_id) else {
            self.chat_widget.add_info_message(
                "Selected subagent is no longer available.".to_string(),
                /*hint*/ None,
            );
            return;
        };
        if entry.is_closed {
            self.chat_widget
                .add_info_message(format!("{label} is already closed."), /*hint*/ None);
            return;
        }
        let is_running = entry.is_running;
        match app_server.thread_compact_start(thread_id).await {
            Ok(()) => {
                let message = if is_running {
                    format!("Queued compaction for {label} at its next safe boundary.")
                } else {
                    format!("Started compaction for {label}.")
                };
                self.chat_widget.add_info_message(message, /*hint*/ None);
                self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
            }
            Err(error) => {
                self.chat_widget
                    .add_error_message(format!("Failed to compact {label}: {error:#}"));
                self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
            }
        }
    }

    pub(super) async fn shake_agent_picker_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        let Some(scope_root) = self.current_conversation_root_thread_id() else {
            return;
        };
        if thread_id == scope_root
            || !self.thread_in_conversation_scope(thread_id, Some(scope_root))
        {
            return;
        }
        let label = self.thread_label(thread_id);
        let Some(entry) = self.agents().get(&thread_id) else {
            self.chat_widget.add_info_message(
                "Selected subagent is no longer available.".to_string(),
                /*hint*/ None,
            );
            return;
        };
        if entry.is_closed {
            self.chat_widget
                .add_info_message(format!("{label} is already closed."), /*hint*/ None);
            return;
        }
        let is_running = entry.is_running;
        let mode = codex_protocol::protocol::ShakeMode::Elide;
        let response = match app_server.thread_shake_preview(thread_id, mode).await {
            Ok(response) => response,
            Err(error) => {
                self.chat_widget
                    .add_error_message(format!("Failed to preview shake for {label}: {error:#}"));
                self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
                return;
            }
        };
        let preview = response.preview;
        if let Some(reason) = preview.unavailable_reason {
            self.chat_widget
                .add_info_message(format!("{label}: {reason}"), /*hint*/ None);
            return;
        }
        if preview.tool_outputs == 0
            && preview.text_blocks == 0
            && preview.images == 0
            && preview.thinking_blocks == 0
        {
            self.chat_widget
                .add_info_message(format!("Nothing to shake for {label}."), /*hint*/ None);
            return;
        }
        let freed = preview
            .tokens_before
            .saturating_sub(preview.tokens_after)
            .max(0);
        let percent = if preview.tokens_before > 0 {
            100.0 * freed as f64 / preview.tokens_before as f64
        } else {
            0.0
        };
        let timing = if is_running {
            " Runs at the next safe boundary without interrupting the active turn."
        } else {
            ""
        };
        let subtitle = format!(
            "Frees ~{} of {} ({percent:.0}%), {} tool outputs + {} text blocks recoverable.{timing}",
            format_compact_shake_tokens(freed),
            format_compact_shake_tokens(preview.tokens_before),
            preview.tool_outputs,
            preview.text_blocks,
        );
        let fingerprint = preview.fingerprint;
        self.chat_widget.show_selection_view(SelectionViewParams {
            view_id: Some(AGENT_PICKER_SHAKE_CONFIRM_VIEW_ID),
            title: Some(format!("Shake {label} ({})?", mode.as_str())),
            subtitle: Some(subtitle),
            items: vec![
                SelectionItem {
                    name: format!("Shake {label}"),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::ConfirmShakeAgentThread {
                            thread_id,
                            mode,
                            expected_fingerprint: fingerprint.clone(),
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Cancel".to_string(),
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        });
    }

    pub(super) async fn confirm_shake_agent_picker_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        mode: codex_protocol::protocol::ShakeMode,
        expected_fingerprint: String,
    ) {
        let Some(scope_root) = self.current_conversation_root_thread_id() else {
            return;
        };
        if thread_id == scope_root
            || !self.thread_in_conversation_scope(thread_id, Some(scope_root))
        {
            return;
        }
        let label = self.thread_label(thread_id);
        let Some(entry) = self.agents().get(&thread_id) else {
            self.chat_widget.add_info_message(
                "Selected subagent is no longer available.".to_string(),
                /*hint*/ None,
            );
            return;
        };
        if entry.is_closed {
            self.chat_widget
                .add_info_message(format!("{label} is already closed."), /*hint*/ None);
            return;
        }
        let is_running = entry.is_running;
        match app_server
            .thread_shake_start(thread_id, mode, expected_fingerprint)
            .await
        {
            Ok(()) => {
                let message = if is_running {
                    format!(
                        "Queued shake ({}) for {label} at its next safe boundary.",
                        mode.as_str()
                    )
                } else {
                    format!("Started shake ({}) for {label}.", mode.as_str())
                };
                self.chat_widget.add_info_message(message, /*hint*/ None);
                self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
            }
            Err(error) => {
                self.chat_widget
                    .add_error_message(format!("Failed to shake {label}: {error:#}"));
                self.refresh_agent_picker_threads_for_scope(app_server, scope_root);
            }
        }
    }

    pub(super) fn dismiss_inactive_subagents(&mut self) {
        if let Some(side_id) = self.current_side_conversation_id() {
            self.agents_mut().dismiss_inactive_side_subagents(side_id);
            self.update_agent_picker_rows_if_present();
        } else if let Some(root) = self.root_thread_id() {
            self.agents_mut().dismiss_inactive_subagents(root);
            self.update_agent_picker_rows_if_present();
        }
    }

    async fn close_subagent_on_backend(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> (Vec<ThreadId>, Result<()>) {
        let is_temporary_side_subagent = self
            .owning_side_thread_id(thread_id)
            .and_then(|side_id| self.threads.side_threads.get(&side_id))
            .is_some_and(|side| {
                side.storage == crate::app_server_session::SideChatStorage::Temporary
            });
        if is_temporary_side_subagent {
            let mut targets = self.agents().descendants_of(thread_id);
            targets.push(thread_id);
            let mut closed = Vec::with_capacity(targets.len());
            for target_id in targets {
                let turn_id = self.active_turn_id_for_thread(target_id).await;
                let attachment = self
                    .threads
                    .thread_event_channels
                    .get(&target_id)
                    .map(ThreadEventChannel::attachment);
                if let Err(err) = super::side::interrupt_subagent_for_close(
                    app_server, target_id, turn_id, attachment,
                )
                .await
                {
                    return (closed, Err(err.into()));
                }
                if let Err(err) = app_server.thread_unsubscribe(target_id).await {
                    return (closed, Err(err));
                }
                closed.push(target_id);
            }
            (closed, Ok(()))
        } else {
            match app_server.thread_agent_close(thread_id).await {
                Ok(()) => (vec![thread_id], Ok(())),
                Err(err) => (Vec::new(), Err(err)),
            }
        }
    }

    async fn active_subtree_summary(
        &self,
        scope_root: ThreadId,
        thread_id: ThreadId,
    ) -> (bool, usize) {
        let in_side = self.threads.side_threads.contains_key(&scope_root);
        let mut subtree = if in_side {
            self.agents().side_subtree_threads(scope_root, &[thread_id])
        } else {
            self.agents()
                .session_subtree_threads(scope_root, &[thread_id])
        };
        if !subtree.contains(&thread_id) {
            subtree.push(thread_id);
        }
        let mut target_active = false;
        let mut active_descendants = 0usize;
        for member_id in subtree {
            let Some(entry) = self.agents().get(&member_id) else {
                continue;
            };
            if entry.is_closed {
                continue;
            }
            let is_active = entry.is_running
                || self.agents().is_awaiting_first_turn(&member_id)
                || self
                    .agents()
                    .pending_jobs(&member_id)
                    .is_some_and(|jobs| !jobs.is_empty())
                || self.active_turn_id_for_thread(member_id).await.is_some();
            if is_active {
                if member_id == thread_id {
                    target_active = true;
                } else {
                    active_descendants += 1;
                }
            }
        }
        (target_active, active_descendants)
    }

    pub(super) async fn request_close_agent_picker_thread(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<()> {
        let Some(scope_root) = self.current_conversation_root_thread_id() else {
            return Ok(());
        };
        if thread_id == scope_root
            || !self.thread_in_conversation_scope(thread_id, Some(scope_root))
            || self.agents().get(&thread_id).is_none()
        {
            return Ok(());
        }
        let (target_active, active_descendants) =
            self.active_subtree_summary(scope_root, thread_id).await;
        if !target_active && active_descendants == 0 {
            return self
                .close_agent_picker_thread(tui, app_server, thread_id)
                .await;
        }
        let label = self.thread_label(thread_id);
        let subtitle = if target_active && active_descendants > 0 {
            let noun = if active_descendants == 1 {
                "descendant"
            } else {
                "descendants"
            };
            format!(
                "{label} and {active_descendants} {noun} are still active. Closing will stop their work and close this subtree."
            )
        } else if active_descendants > 0 {
            let (noun, verb) = if active_descendants == 1 {
                ("descendant", "is")
            } else {
                ("descendants", "are")
            };
            format!(
                "{active_descendants} {noun} in this subtree {verb} still active. Closing will stop their work and close this subtree."
            )
        } else {
            format!(
                "{label} is still active. Closing will stop its current work and close this subtree."
            )
        };
        self.chat_widget.show_selection_view(SelectionViewParams {
            view_id: Some(AGENT_PICKER_CLOSE_CONFIRM_VIEW_ID),
            title: Some(format!("Close {label}?")),
            subtitle: Some(subtitle),
            items: vec![
                SelectionItem {
                    name: "Cancel".to_string(),
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Close active subtree".to_string(),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::ConfirmCloseAgentThread(thread_id));
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        });
        Ok(())
    }

    pub(super) async fn close_agent_picker_thread(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<()> {
        let Some(scope_root) = self.current_conversation_root_thread_id() else {
            return Ok(());
        };
        if thread_id == scope_root
            || !self.thread_in_conversation_scope(thread_id, Some(scope_root))
            || self.agents().get(&thread_id).is_none()
        {
            return Ok(());
        }
        let selected_idx = self
            .chat_widget
            .selected_index_for_present_view(AGENT_PICKER_VIEW_ID)
            .or_else(|| {
                let closing_key = thread_id.to_string();
                self.agent_picker_selection_view_params(/*selected*/ None)
                    .items
                    .iter()
                    .position(|item| item.selection_key.as_deref() == Some(closing_key.as_str()))
            });
        // Switching first respects permission/setup blockers and keeps the displayed
        // transcript outside the subtree before the backend stops it.
        self.select_agent_thread_and_discard_side(tui, app_server, scope_root)
            .await?;
        if self.active_thread_id() != Some(scope_root)
            || self.current_displayed_thread_id() != Some(scope_root)
        {
            return Ok(());
        }
        let (closed_threads, result) = self.close_subagent_on_backend(app_server, thread_id).await;
        // The backend closed the agent subtree (or any already-unsubscribed descendants before a
        // later failure); descendants follow their archive notifications or explicit unsubscribes.
        for closed_id in closed_threads {
            self.mark_agent_picker_thread_closed(closed_id);
            self.set_agent_picker_thread_visibility(closed_id, AgentPickerThreadVisibility::Hidden);
        }
        if let Err(error) = result {
            self.chat_widget
                .add_error_message(format!("Failed to close agent: {error:#}"));
            return Ok(());
        }
        if self.root_thread_id() == Some(scope_root)
            && !self.agents_mut().queue_picker_refresh(scope_root)
        {
            self.refresh_agent_picker_threads(app_server, scope_root);
        }
        let mut params = self.agent_picker_selection_view_params(selected_idx);
        // An out-of-bounds initial selection falls back to row 0, so clamp explicitly
        // when archiving the final row.
        if let Some(selected_idx) = selected_idx {
            params.initial_selected_idx =
                Some(selected_idx.min(params.items.len().saturating_sub(/*rhs*/ 1)));
        }
        self.chat_widget.show_selection_view(params);
        Ok(())
    }

    /// Closes every idle subagent through the same backend close path as the per-row close.
    pub(super) async fn close_idle_agent_picker_threads(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
    ) -> Result<()> {
        let Some(scope_root) = self.current_conversation_root_thread_id() else {
            return Ok(());
        };
        let in_side = self.threads.side_threads.contains_key(&scope_root);
        let targets = if in_side {
            self.agents().side_idle_close_targets(scope_root)
        } else {
            self.agents().idle_close_targets(scope_root)
        };
        if targets.is_empty() {
            self.chat_widget.add_info_message(
                "No idle subagents to close.".to_string(),
                /*hint*/ None,
            );
            return Ok(());
        }
        let closing = if in_side {
            self.agents().side_subtree_threads(scope_root, &targets)
        } else {
            self.agents().session_subtree_threads(scope_root, &targets)
        };
        if self
            .active_thread_id()
            .is_some_and(|thread_id| closing.contains(&thread_id))
            || self
                .current_displayed_thread_id()
                .is_some_and(|thread_id| closing.contains(&thread_id))
        {
            // As with the per-row close, leave the subtree before the backend stops it.
            self.select_agent_thread_and_discard_side(tui, app_server, scope_root)
                .await?;
            if self.active_thread_id() != Some(scope_root)
                || self.current_displayed_thread_id() != Some(scope_root)
            {
                return Ok(());
            }
        }
        let mut closed = 0usize;
        let mut failures = Vec::new();
        for thread_id in targets {
            let (closed_threads, result) =
                self.close_subagent_on_backend(app_server, thread_id).await;
            for closed_id in closed_threads {
                self.mark_agent_picker_thread_closed(closed_id);
                self.set_agent_picker_thread_visibility(
                    closed_id,
                    AgentPickerThreadVisibility::Hidden,
                );
            }
            match result {
                Ok(()) => closed += 1,
                Err(error) => failures.push(format!("{error:#}")),
            }
        }
        if !in_side && !self.agents_mut().queue_picker_refresh(scope_root) {
            self.refresh_agent_picker_threads(app_server, scope_root);
        }
        let subagents = |count: usize| if count == 1 { "subagent" } else { "subagents" };
        if closed > 0 {
            self.chat_widget.add_info_message(
                format!("Closed {closed} idle {}.", subagents(closed)),
                /*hint*/ None,
            );
        }
        if !failures.is_empty() {
            self.chat_widget.add_error_message(format!(
                "Failed to close {} idle {}: {}",
                failures.len(),
                subagents(failures.len()),
                failures.join("; ")
            ));
        }
        if self.chat_widget.active_view_id() == Some(AGENT_PICKER_VIEW_ID) {
            self.update_agent_picker_rows_if_present();
        } else {
            let params = self.agent_picker_selection_view_params(/*selected*/ None);
            self.chat_widget.show_selection_view(params);
        }
        Ok(())
    }

    pub(super) fn set_agent_picker_thread_visibility(
        &mut self,
        thread_id: ThreadId,
        visibility: AgentPickerThreadVisibility,
    ) {
        self.update_agent_picker_thread_visibility(thread_id, visibility);
        self.update_agent_picker_rows_if_present();
        self.sync_active_subagents();
    }

    pub(super) fn update_agent_picker_thread_visibility(
        &mut self,
        thread_id: ThreadId,
        visibility: AgentPickerThreadVisibility,
    ) {
        // Hiding a thread also stops it in the navigation state.
        if matches!(visibility, AgentPickerThreadVisibility::Hidden)
            && let Some(channel) = self.threads.thread_event_channels.get_mut(&thread_id)
        {
            channel.mark_replay_only();
        }
        self.agents_mut()
            .set_picker_thread_visibility(thread_id, visibility);
    }

    pub(super) fn handle_agent_picker_visibility_notification(
        &mut self,
        app_server: &AppServerSession,
        notification: &ServerNotification,
    ) {
        let Some(visibility) = AgentPickerThreadVisibility::for_notification(notification) else {
            return;
        };
        let ServerNotificationThreadTarget::Thread(thread_id) =
            server_notification_thread_target(notification)
        else {
            return;
        };
        let refresh_uncached_thread = matches!(visibility, AgentPickerThreadVisibility::Visible)
            && self.agents().get(&thread_id).is_none();
        if matches!(notification, ServerNotification::ThreadArchived(_))
            && (self.threads.side_threads.contains_key(&thread_id)
                || self
                    .threads
                    .sidebars
                    .values()
                    .any(|pane| pane.chat_tabs().choice_index(thread_id).is_some()))
        {
            self.app_event_tx.send(AppEvent::SideChatArchived {
                backend_id: app_server.backend_id(),
                target: thread_id,
            });
        }
        // Archiving closes subagents in the backend, so they leave the session counts for good.
        if matches!(notification, ServerNotification::ThreadArchived(_))
            && self.root_thread_id() != Some(thread_id)
            && self.agents().get(&thread_id).is_some()
        {
            self.mark_agent_picker_thread_closed(thread_id);
        }
        self.set_agent_picker_thread_visibility(thread_id, visibility);
        if refresh_uncached_thread
            && let Some(primary_thread_id) = self.root_thread_id()
            && !self.agents_mut().queue_picker_refresh(primary_thread_id)
        {
            self.refresh_agent_picker_threads(app_server, primary_thread_id);
        }
    }
}

fn format_compact_shake_tokens(tokens: i64) -> String {
    if tokens < 1_000 {
        tokens.to_string()
    } else {
        format!(
            "{}k",
            codex_protocol::num_format::format_with_separators((tokens + 500) / 1_000)
        )
    }
}
