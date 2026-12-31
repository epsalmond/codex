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
use tokio::sync::watch;

pub(crate) const LOADING_VIEW_ID: &str = "context-settings-loading";
pub(crate) const MAIN_VIEW_ID: &str = "context-settings";
pub(crate) const SUBPICKER_VIEW_ID: &str = "context-settings-editor";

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
        dismissed: watch::Receiver<()>,
        notice: Option<String>,
        selected_idx: Option<usize>,
    },
    Loaded {
        backend: BackendId,
        thread_id: ThreadId,
        dismissed: watch::Receiver<()>,
        result: Result<ThreadContextSettingsReadResponse, String>,
        notice: Option<String>,
        selected_idx: Option<usize>,
    },
    RefreshActive {
        thread_id: ThreadId,
    },
    RefreshedActive {
        backend: BackendId,
        thread_id: ThreadId,
        result: Result<ThreadContextSettingsReadResponse, String>,
    },
    Edit {
        target: ContextTarget,
        response: Box<ThreadContextSettingsReadResponse>,
        field: EditableField,
        dismissed: watch::Receiver<()>,
        selected_idx: usize,
    },
    PromptCustom {
        target: ContextTarget,
        response: Box<ThreadContextSettingsReadResponse>,
        field: CustomInputField,
        dismissed: watch::Receiver<()>,
        selected_idx: usize,
    },
    ApplyCustom {
        target: ContextTarget,
        response: Box<ThreadContextSettingsReadResponse>,
        field: CustomInputField,
        raw_input: String,
        dismissed: watch::Receiver<()>,
        selected_idx: usize,
    },
    Update {
        target: ContextTarget,
        update: ThreadContextSettingsUpdate,
        summary: String,
        dismissed: watch::Receiver<()>,
        selected_idx: usize,
    },
    Updated {
        backend: BackendId,
        thread_id: ThreadId,
        dismissed: watch::Receiver<()>,
        result: Result<ThreadContextSettingsReadResponse, String>,
        summary: String,
        selected_idx: usize,
    },
}

pub(crate) fn loading(
    thread_id: ThreadId,
    target_label: Option<&str>,
    keymap: &ListKeymap,
) -> (SelectionViewParams, Event) {
    let (view, dismissed) = view::loading_view(target_label, keymap);
    (
        view,
        Event::Load {
            thread_id,
            dismissed,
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
            mut dismissed,
            notice,
            selected_idx,
        } => {
            let tx = app.app_event_tx.clone();
            let handle = server.request_handle();
            let offline = app.reconnect.offline;
            tokio::spawn(async move {
                let result = if offline {
                    Err("Reconnect to the app server to manage thread context settings.".into())
                } else {
                    tokio::select! {
                        _ = dismissed.changed() => return,
                        result = rpc::read_context_settings(&handle, thread_id) => result,
                    }
                };
                tx.send(AppEvent::ContextSettings(Event::Loaded {
                    backend,
                    thread_id,
                    dismissed,
                    result,
                    notice,
                    selected_idx,
                }));
            });
        }
        Event::Loaded {
            backend: origin,
            thread_id,
            dismissed,
            result,
            notice,
            selected_idx,
        } => {
            if origin != backend
                || !matches!(dismissed.has_changed(), Ok(false))
                || displayed_thread_id(app) != Some(thread_id)
            {
                return;
            }
            let target = resolve_target(app, thread_id, result.as_ref().ok());
            let now = chrono::Utc::now().timestamp();
            let keymap = app.keymap.list.clone();
            let params = match result {
                Ok(response) => {
                    let (params, _) =
                        view::main_view(&target, &response, &keymap, notice, selected_idx, now);
                    params
                }
                Err(error) => view::load_error_view(&target, error, &keymap),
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
            let tx = app.app_event_tx.clone();
            let handle = server.request_handle();
            tokio::spawn(async move {
                let result = rpc::read_context_settings(&handle, thread_id).await;
                tx.send(AppEvent::ContextSettings(Event::RefreshedActive {
                    backend,
                    thread_id,
                    result,
                }));
            });
        }
        Event::RefreshedActive {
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
            let selected_idx = app.chat_widget.selected_index_for_active_view(MAIN_VIEW_ID);
            let target = resolve_target(app, thread_id, Some(&response));
            let now = chrono::Utc::now().timestamp();
            let keymap = app.keymap.list.clone();
            let (params, _) = view::main_view(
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
            target,
            response,
            field,
            dismissed,
            selected_idx,
        } => {
            if !matches!(dismissed.has_changed(), Ok(false))
                || displayed_thread_id(app) != Some(target.thread_id)
                || !app.chat_widget.active_view_is(MAIN_VIEW_ID)
            {
                return;
            }
            let keymap = app.keymap.list.clone();
            let params =
                view::subpicker_view(&target, &response, field, &keymap, dismissed, selected_idx);
            app.thread_views
                .current_mut()
                .chat_widget
                .show_selection_view(params);
            tui.frame_requester().schedule_frame();
        }
        Event::PromptCustom {
            target,
            response,
            field,
            dismissed,
            selected_idx,
        } => {
            if !matches!(dismissed.has_changed(), Ok(false))
                || displayed_thread_id(app) != Some(target.thread_id)
            {
                return;
            }
            let prompt = view::custom_prompt_view(
                target,
                response,
                field,
                dismissed,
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
            target,
            response,
            field,
            raw_input,
            dismissed,
            selected_idx,
        } => {
            if !matches!(dismissed.has_changed(), Ok(false))
                || displayed_thread_id(app) != Some(target.thread_id)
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
                            target,
                            update,
                            summary,
                            dismissed,
                            selected_idx,
                        },
                    );
                }
                Err(error) => {
                    let now = chrono::Utc::now().timestamp();
                    let keymap = app.keymap.list.clone();
                    let (params, _) = view::main_view(
                        &target,
                        &response,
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
            target,
            update,
            summary,
            mut dismissed,
            selected_idx,
        } => {
            if !matches!(dismissed.has_changed(), Ok(false))
                || displayed_thread_id(app) != Some(target.thread_id)
            {
                return;
            }
            let thread_id = target.thread_id;
            let tx = app.app_event_tx.clone();
            let handle = server.request_handle();
            let offline = app.reconnect.offline;
            tokio::spawn(async move {
                let result = if offline {
                    Err("Reconnect to the app server to update thread context settings.".into())
                } else {
                    tokio::select! {
                        _ = dismissed.changed() => return,
                        result = rpc::update_and_read_context_settings(&handle, thread_id, update) => result,
                    }
                };
                tx.send(AppEvent::ContextSettings(Event::Updated {
                    backend,
                    thread_id,
                    dismissed,
                    result,
                    summary,
                    selected_idx,
                }));
            });
        }
        Event::Updated {
            backend: origin,
            thread_id,
            dismissed,
            result,
            summary,
            selected_idx,
        } => {
            if origin != backend
                || !matches!(dismissed.has_changed(), Ok(false))
                || displayed_thread_id(app) != Some(thread_id)
            {
                return;
            }
            let target = resolve_target(app, thread_id, result.as_ref().ok());
            let now = chrono::Utc::now().timestamp();
            let keymap = app.keymap.list.clone();
            let params = match result {
                Ok(response) => {
                    let notice = update_success_notice(&summary, &response);
                    let (params, _) = view::main_view(
                        &target,
                        &response,
                        &keymap,
                        Some(notice),
                        Some(selected_idx),
                        now,
                    );
                    params
                }
                Err(error) => view::load_error_view(&target, error, &keymap),
            };
            let chat = &mut app.thread_views.current_mut().chat_widget;
            if chat.replace_selection_view_if_present(MAIN_VIEW_ID, params) {
                tui.frame_requester().schedule_frame();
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
