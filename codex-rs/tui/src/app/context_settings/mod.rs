//! Interactive `/context` inspector and editor backed by shared app-server v2 thread controls.
//!
//! Uses `thread/contextSettings/read` and narrow `thread/settings/update` (`contextSettings`
//! only) for both the root thread and any currently viewed loaded open multi-agent v2 child
//! thread. Reads and writes never start a turn, execute Shake or compaction, or rewrite
//! `config.toml`.

mod parse;
pub(crate) mod rpc;
pub(crate) mod view;

#[cfg(test)]
#[path = "context_settings_tests.rs"]
mod tests;

use super::App;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::backend_id::BackendId;
use crate::bottom_pane::SelectionViewParams;
use crate::keymap::ListKeymap;
use crate::tui::Tui;
use codex_app_server_protocol::ThreadContextSettingsOverrides;
use codex_app_server_protocol::ThreadContextSettingsReadResponse;
use codex_app_server_protocol::ThreadContextSettingsUpdate;
use codex_protocol::ThreadId;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::watch;

pub(crate) const LOADING_VIEW_ID: &str = "context-settings-loading";
pub(crate) const MAIN_VIEW_ID: &str = "context-settings";
pub(crate) const SUBPICKER_VIEW_ID: &str = "context-settings-editor";

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// Open-screen lifecycle state for `/context`, decoupled from individual
/// `ListSelectionView` re-renders so background `ThreadSettingsUpdated`
/// refreshes never cancel in-flight updates or drop pending editor handoffs.
#[derive(Debug)]
pub(crate) struct SessionState {
    session_id: u64,
    backend: BackendId,
    thread_id: ThreadId,
    cancel: watch::Sender<()>,
    latest_update_seq: u64,
    rendered_update_seq: u64,
    latest_refresh_seq: u64,
    rendered_refresh_seq: u64,
    in_flight_updates: usize,
    last_rendered: Option<(ContextTarget, ThreadContextSettingsReadResponse)>,
    last_rendered_revision: Option<(u64, Option<u64>)>,
    has_notice: bool,
}

impl SessionState {
    fn new(backend: BackendId, thread_id: ThreadId) -> Self {
        let (cancel, _rx) = watch::channel(());
        Self {
            session_id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            backend,
            thread_id,
            cancel,
            latest_update_seq: 0,
            rendered_update_seq: 0,
            latest_refresh_seq: 0,
            rendered_refresh_seq: 0,
            in_flight_updates: 0,
            last_rendered: None,
            last_rendered_revision: None,
            has_notice: false,
        }
    }

    fn matches(&self, session_id: u64, backend: BackendId, thread_id: ThreadId) -> bool {
        self.session_id == session_id && self.backend == backend && self.thread_id == thread_id
    }

    fn record_rendered(
        &mut self,
        target: ContextTarget,
        response: ThreadContextSettingsReadResponse,
        has_notice: bool,
    ) {
        self.last_rendered_revision = Some((
            response.snapshot.published_revision,
            response.snapshot.captured_revision,
        ));
        self.last_rendered = Some((target, response));
        self.has_notice = has_notice;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContextTarget {
    pub(crate) thread_id: ThreadId,
    pub(crate) label: Option<String>,
    pub(crate) is_child: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditableField {
    ShakeThreshold,
    ShakeMinElidablePercent,
    ShakeMinSavingsTokens,
    CompactionThreshold,
    CompactionScope,
    PostTurnCompactionPercent,
    ChildReductionThresholdTokens,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CustomInputField {
    ShakeThreshold,
    ShakeMinElidablePercent,
    ShakeMinSavingsTokens,
    CompactionThreshold,
    PostTurnCompactionPercent,
    ChildReductionThresholdTokens,
}

#[derive(Debug)]
pub(crate) enum Event {
    Load {
        thread_id: ThreadId,
        loading_dismissed: watch::Receiver<()>,
        notice: Option<String>,
        selected_idx: Option<usize>,
    },
    Loaded {
        session_id: u64,
        backend: BackendId,
        thread_id: ThreadId,
        loading_dismissed: watch::Receiver<()>,
        result: Result<ThreadContextSettingsReadResponse, String>,
        notice: Option<String>,
        selected_idx: Option<usize>,
    },
    RefreshActive {
        thread_id: ThreadId,
    },
    RefreshedActive {
        session_id: u64,
        seq: u64,
        backend: BackendId,
        thread_id: ThreadId,
        result: Result<ThreadContextSettingsReadResponse, String>,
    },
    Edit {
        session_id: u64,
        target: ContextTarget,
        response: Box<ThreadContextSettingsReadResponse>,
        field: EditableField,
        selected_idx: usize,
    },
    PromptCustom {
        session_id: u64,
        target: ContextTarget,
        response: Box<ThreadContextSettingsReadResponse>,
        field: CustomInputField,
        selected_idx: usize,
    },
    ApplyCustom {
        session_id: u64,
        target: ContextTarget,
        response: Box<ThreadContextSettingsReadResponse>,
        field: CustomInputField,
        raw_input: String,
        selected_idx: usize,
    },
    Update {
        session_id: u64,
        target: ContextTarget,
        update: ThreadContextSettingsUpdate,
        summary: String,
        selected_idx: usize,
    },
    Updated {
        session_id: u64,
        seq: u64,
        backend: BackendId,
        thread_id: ThreadId,
        result: Result<ThreadContextSettingsReadResponse, rpc::UpdateError>,
        summary: String,
        selected_idx: usize,
    },
    Dismissed {
        session_id: u64,
    },
}

pub(crate) fn loading(
    thread_id: ThreadId,
    target_label: Option<&str>,
    keymap: &ListKeymap,
) -> (SelectionViewParams, Event) {
    let (view, loading_dismissed) = view::loading_view(target_label, keymap);
    (
        view,
        Event::Load {
            thread_id,
            loading_dismissed,
            notice: None,
            selected_idx: None,
        },
    )
}

pub(crate) fn handle(app: &mut App, tui: &mut Tui, server: &AppServerSession, event: Event) {
    let backend = server.backend_id();
    match event {
        Event::Load {
            thread_id,
            mut loading_dismissed,
            notice,
            selected_idx,
        } => {
            if !matches!(loading_dismissed.has_changed(), Ok(false))
                || displayed_thread_id(app) != Some(thread_id)
            {
                return;
            }
            if let Some(previous) = app.context_settings_session.take() {
                previous.cancel.send_replace(());
            }
            let session = SessionState::new(backend, thread_id);
            let session_id = session.session_id;
            let mut session_cancelled = session.cancel.subscribe();
            app.context_settings_session = Some(session);

            let tx = app.app_event_tx.clone();
            let handle = server.request_handle();
            let offline = app.reconnect.offline;
            tokio::spawn(async move {
                let result = if offline {
                    Err("Reconnect to the app server to manage thread context settings.".into())
                } else {
                    tokio::select! {
                        _ = loading_dismissed.changed() => return,
                        _ = session_cancelled.changed() => return,
                        result = rpc::read_context_settings(&handle, thread_id) => result,
                    }
                };
                tx.send(AppEvent::ContextSettings(Event::Loaded {
                    session_id,
                    backend,
                    thread_id,
                    loading_dismissed,
                    result,
                    notice,
                    selected_idx,
                }));
            });
        }
        Event::Loaded {
            session_id,
            backend: origin,
            thread_id,
            loading_dismissed,
            result,
            notice,
            selected_idx,
        } => {
            if origin != backend
                || !matches!(loading_dismissed.has_changed(), Ok(false))
                || displayed_thread_id(app) != Some(thread_id)
                || !app
                    .context_settings_session
                    .as_ref()
                    .is_some_and(|session| session.matches(session_id, backend, thread_id))
            {
                return;
            }
            let target = resolve_target(app, thread_id, result.as_ref().ok());
            let now = chrono::Utc::now().timestamp();
            let keymap = app.keymap.list.clone();
            let params = match result {
                Ok(response) => {
                    if let Some(session) = app.context_settings_session.as_mut() {
                        session.record_rendered(target.clone(), response.clone(), notice.is_some());
                    }
                    view::main_view(
                        session_id,
                        &target,
                        &response,
                        &keymap,
                        notice,
                        selected_idx,
                        now,
                    )
                }
                Err(error) => view::load_error_view(session_id, &target, error, &keymap),
            };
            let chat = &mut app.thread_views.current_mut().chat_widget;
            if !chat.replace_selection_view_if_present(LOADING_VIEW_ID, params) {
                return;
            }
            tui.frame_requester().schedule_frame();
        }
        Event::RefreshActive { thread_id } => {
            if app.reconnect.offline
                || displayed_thread_id(app) != Some(thread_id)
                || !app.chat_widget.active_view_is(MAIN_VIEW_ID)
            {
                return;
            }
            let Some(session) = app
                .context_settings_session
                .as_mut()
                .filter(|session| session.backend == backend && session.thread_id == thread_id)
            else {
                return;
            };
            session.latest_refresh_seq = session.latest_refresh_seq.saturating_add(1);
            let seq = session.latest_refresh_seq;
            let session_id = session.session_id;
            let mut session_cancelled = session.cancel.subscribe();

            let tx = app.app_event_tx.clone();
            let handle = server.request_handle();
            tokio::spawn(async move {
                let result = tokio::select! {
                    _ = session_cancelled.changed() => return,
                    result = rpc::read_context_settings(&handle, thread_id) => result,
                };
                tx.send(AppEvent::ContextSettings(Event::RefreshedActive {
                    session_id,
                    seq,
                    backend,
                    thread_id,
                    result,
                }));
            });
        }
        Event::RefreshedActive {
            session_id,
            seq,
            backend: origin,
            thread_id,
            result,
        } => {
            if origin != backend
                || displayed_thread_id(app) != Some(thread_id)
                || !app.chat_widget.active_view_is(MAIN_VIEW_ID)
            {
                return;
            }
            let Ok(response) = result else {
                return;
            };
            let new_rev = (
                response.snapshot.published_revision,
                response.snapshot.captured_revision,
            );
            {
                let Some(session) = app
                    .context_settings_session
                    .as_ref()
                    .filter(|session| session.matches(session_id, backend, thread_id))
                else {
                    return;
                };
                // Drop refreshes started before a newer `Updated` or `RefreshedActive` rendered.
                if seq <= session.rendered_refresh_seq {
                    return;
                }
                if let Some((old_pub, old_cap)) = session.last_rendered_revision {
                    if new_rev.0 < old_pub {
                        return;
                    }
                    // Preserve an active confirmation/error notice (or avoid churn during
                    // an in-flight update) when the revision state did not advance.
                    if new_rev.0 == old_pub
                        && new_rev.1 == old_cap
                        && (session.has_notice || session.in_flight_updates > 0)
                    {
                        return;
                    }
                }
            }
            let selected_idx = app.chat_widget.selected_index_for_active_view(MAIN_VIEW_ID);
            let target = resolve_target(app, thread_id, Some(&response));
            if let Some(session) = app.context_settings_session.as_mut() {
                session.rendered_refresh_seq = seq;
                session.record_rendered(
                    target.clone(),
                    response.clone(),
                    /*has_notice*/ false,
                );
            }
            let now = chrono::Utc::now().timestamp();
            let keymap = app.keymap.list.clone();
            let params = view::main_view(
                session_id,
                &target,
                &response,
                &keymap,
                /*notice*/ None,
                selected_idx,
                now,
            );
            let chat = &mut app.thread_views.current_mut().chat_widget;
            if chat.replace_selection_view_if_present(MAIN_VIEW_ID, params) {
                tui.frame_requester().schedule_frame();
            }
        }
        Event::Edit {
            session_id,
            target,
            response,
            field,
            selected_idx,
        } => {
            if displayed_thread_id(app) != Some(target.thread_id)
                || !app.chat_widget.active_view_is(MAIN_VIEW_ID)
                || !app
                    .context_settings_session
                    .as_ref()
                    .is_some_and(|session| session.matches(session_id, backend, target.thread_id))
            {
                return;
            }
            let keymap = app.keymap.list.clone();
            let params =
                view::subpicker_view(session_id, &target, &response, field, &keymap, selected_idx);
            app.thread_views
                .current_mut()
                .chat_widget
                .show_selection_view(params);
            tui.frame_requester().schedule_frame();
        }
        Event::PromptCustom {
            session_id,
            target,
            response,
            field,
            selected_idx,
        } => {
            if displayed_thread_id(app) != Some(target.thread_id)
                || !app
                    .context_settings_session
                    .as_ref()
                    .is_some_and(|session| session.matches(session_id, backend, target.thread_id))
            {
                return;
            }
            let prompt = view::custom_prompt_view(
                session_id,
                target,
                response,
                field,
                selected_idx,
                app.app_event_tx.clone(),
            );
            app.thread_views
                .current_mut()
                .chat_widget
                .show_text_prompt(prompt);
            tui.frame_requester().schedule_frame();
        }
        Event::ApplyCustom {
            session_id,
            target,
            response,
            field,
            raw_input,
            selected_idx,
        } => {
            if displayed_thread_id(app) != Some(target.thread_id)
                || !app
                    .context_settings_session
                    .as_ref()
                    .is_some_and(|session| session.matches(session_id, backend, target.thread_id))
            {
                return;
            }
            match parse_custom_update(field, &raw_input) {
                Ok((update, summary)) => {
                    handle(
                        app,
                        tui,
                        server,
                        Event::Update {
                            session_id,
                            target,
                            update,
                            summary,
                            selected_idx,
                        },
                    );
                }
                Err(error) => {
                    let (render_target, render_response) = app
                        .context_settings_session
                        .as_ref()
                        .and_then(|session| session.last_rendered.clone())
                        .unwrap_or((target, *response));
                    if let Some(session) = app.context_settings_session.as_mut() {
                        session.rendered_refresh_seq = session.latest_refresh_seq;
                        session.record_rendered(
                            render_target.clone(),
                            render_response.clone(),
                            /*has_notice*/ true,
                        );
                    }
                    let now = chrono::Utc::now().timestamp();
                    let keymap = app.keymap.list.clone();
                    let params = view::main_view(
                        session_id,
                        &render_target,
                        &render_response,
                        &keymap,
                        Some(error),
                        Some(selected_idx),
                        now,
                    );
                    let chat = &mut app.thread_views.current_mut().chat_widget;
                    if chat.replace_selection_view_if_present(MAIN_VIEW_ID, params) {
                        tui.frame_requester().schedule_frame();
                    }
                }
            }
        }
        Event::Update {
            session_id,
            target,
            update,
            summary,
            selected_idx,
        } => {
            if displayed_thread_id(app) != Some(target.thread_id) {
                return;
            }
            let Some(session) = app
                .context_settings_session
                .as_mut()
                .filter(|session| session.matches(session_id, backend, target.thread_id))
            else {
                return;
            };
            session.latest_update_seq = session.latest_update_seq.saturating_add(1);
            let seq = session.latest_update_seq;
            session.in_flight_updates = session.in_flight_updates.saturating_add(1);
            let mut session_cancelled = session.cancel.subscribe();

            let thread_id = target.thread_id;
            let tx = app.app_event_tx.clone();
            let handle = server.request_handle();
            let offline = app.reconnect.offline;
            tokio::spawn(async move {
                let result = if offline {
                    Err(rpc::UpdateError::UpdateFailed(
                        "Reconnect to the app server to update thread context settings.".into(),
                    ))
                } else {
                    tokio::select! {
                        _ = session_cancelled.changed() => return,
                        result = rpc::update_and_read_context_settings(&handle, thread_id, update) => result,
                    }
                };
                tx.send(AppEvent::ContextSettings(Event::Updated {
                    session_id,
                    seq,
                    backend,
                    thread_id,
                    result,
                    summary,
                    selected_idx,
                }));
            });
        }
        Event::Updated {
            session_id,
            seq,
            backend: origin,
            thread_id,
            result,
            summary,
            selected_idx,
        } => {
            if origin != backend || displayed_thread_id(app) != Some(thread_id) {
                return;
            }
            let prior = {
                let Some(session) = app
                    .context_settings_session
                    .as_mut()
                    .filter(|session| session.matches(session_id, backend, thread_id))
                else {
                    return;
                };
                session.in_flight_updates = session.in_flight_updates.saturating_sub(1);
                if seq < session.rendered_update_seq {
                    return;
                }
                session.rendered_update_seq = seq;
                session.rendered_refresh_seq = session.latest_refresh_seq;
                session.last_rendered.clone()
            };
            let target = resolve_target(app, thread_id, result.as_ref().ok());
            let now = chrono::Utc::now().timestamp();
            let keymap = app.keymap.list.clone();
            let params = match result {
                Ok(response) => {
                    let notice = update_success_notice(&summary, &response);
                    if let Some(session) = app.context_settings_session.as_mut() {
                        session.record_rendered(
                            target.clone(),
                            response.clone(),
                            /*has_notice*/ true,
                        );
                    }
                    view::main_view(
                        session_id,
                        &target,
                        &response,
                        &keymap,
                        Some(notice),
                        Some(selected_idx),
                        now,
                    )
                }
                Err(error) => {
                    let notice = error.notice();
                    if let Some((prior_target, prior_response)) = prior {
                        if let Some(session) = app.context_settings_session.as_mut() {
                            session.record_rendered(
                                prior_target.clone(),
                                prior_response.clone(),
                                /*has_notice*/ true,
                            );
                        }
                        view::main_view(
                            session_id,
                            &prior_target,
                            &prior_response,
                            &keymap,
                            Some(notice),
                            Some(selected_idx),
                            now,
                        )
                    } else {
                        view::load_error_view(session_id, &target, notice, &keymap)
                    }
                }
            };
            let chat = &mut app.thread_views.current_mut().chat_widget;
            if chat.replace_selection_view_if_present(MAIN_VIEW_ID, params) {
                tui.frame_requester().schedule_frame();
            }
        }
        Event::Dismissed { session_id } => {
            if let Some(session) = app
                .context_settings_session
                .take_if(|session| session.session_id == session_id)
            {
                session.cancel.send_replace(());
            }
        }
    }
}

fn displayed_thread_id(app: &App) -> Option<ThreadId> {
    app.current_displayed_thread_id()
        .or_else(|| app.chat_widget.thread_id())
}

fn resolve_target(
    app: &App,
    thread_id: ThreadId,
    response: Option<&ThreadContextSettingsReadResponse>,
) -> ContextTarget {
    let is_side = app.threads.side_threads.contains_key(&thread_id);
    let is_child = !is_side
        && (response.is_some_and(|r| r.snapshot.policy.inherited_child_active_cap.is_some())
            || app.root_thread_id().is_some_and(|root| root != thread_id));
    let label = if is_child {
        Some(app.thread_label(thread_id))
    } else if is_side {
        Some("Side".to_string())
    } else {
        None
    };
    ContextTarget {
        thread_id,
        label,
        is_child,
    }
}

fn update_success_notice(summary: &str, response: &ThreadContextSettingsReadResponse) -> String {
    let snapshot = &response.snapshot;
    if snapshot.pending_next_request {
        match snapshot.captured_revision {
            Some(captured) => format!(
                "{summary} · pending next uncaptured request (rev {}, in-flight rev {captured})",
                snapshot.published_revision
            ),
            None => format!(
                "{summary} · pending next uncaptured request (rev {})",
                snapshot.published_revision
            ),
        }
    } else {
        format!("{summary} · applies at next uncaptured request")
    }
}

fn parse_custom_update(
    field: CustomInputField,
    raw_input: &str,
) -> Result<(ThreadContextSettingsUpdate, String), String> {
    let (overrides, summary) = match field {
        CustomInputField::ShakeThreshold => {
            let value = parse::parse_shake_threshold(raw_input)?;
            let summary = format!(
                "Set auto-shake threshold to {}",
                view::format_shake_threshold(value)
            );
            (
                ThreadContextSettingsOverrides {
                    shake_threshold: Some(value),
                    ..Default::default()
                },
                summary,
            )
        }
        CustomInputField::ShakeMinElidablePercent => {
            let value =
                parse::parse_percent_0_to_100(raw_input, "auto-shake min elidable percent")?;
            (
                ThreadContextSettingsOverrides {
                    shake_min_elidable_percent: Some(value),
                    ..Default::default()
                },
                format!("Set auto-shake min elidable share to {value}%"),
            )
        }
        CustomInputField::ShakeMinSavingsTokens => {
            let value = parse::parse_nonnegative_tokens(raw_input, "auto-shake min savings")?;
            (
                ThreadContextSettingsOverrides {
                    shake_min_savings_tokens: Some(value),
                    ..Default::default()
                },
                format!(
                    "Set auto-shake min savings to {}",
                    crate::status::format_tokens_compact(value)
                ),
            )
        }
        CustomInputField::CompactionThreshold => {
            let value = parse::parse_compaction_threshold(raw_input)?;
            let summary = format!(
                "Set compaction threshold to {}",
                view::format_compaction_threshold(value)
            );
            (
                ThreadContextSettingsOverrides {
                    compaction_threshold: Some(value),
                    ..Default::default()
                },
                summary,
            )
        }
        CustomInputField::PostTurnCompactionPercent => {
            let value = parse::parse_post_turn_compaction_percent(raw_input)?;
            (
                ThreadContextSettingsOverrides {
                    post_turn_compaction_percent: Some(value),
                    ..Default::default()
                },
                format!(
                    "Set post-turn compaction to {}",
                    view::format_post_turn_percent(value)
                ),
            )
        }
        CustomInputField::ChildReductionThresholdTokens => {
            let value = parse::parse_positive_tokens(raw_input, "child reduction threshold")?;
            (
                ThreadContextSettingsOverrides {
                    child_reduction_threshold_tokens: Some(value),
                    ..Default::default()
                },
                format!(
                    "Set child reduction threshold to {}",
                    crate::status::format_tokens_compact(value)
                ),
            )
        }
    };
    Ok((ThreadContextSettingsUpdate::Patch { overrides }, summary))
}
