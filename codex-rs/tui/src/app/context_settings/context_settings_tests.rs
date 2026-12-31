//! Unit, snapshot, and embedded app-server integration tests for `/context`.
#![cfg(test)]

use super::parse::*;
use super::view::*;
use super::*;
use crate::app::tests::make_test_app_with_channels;
use crate::app::tests::test_thread_session;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::ListSelectionView;
use crate::config_panel::ConfigEditor;
use crate::config_panel::ConfigEditorHandoff;
use crate::config_panel::ResumeCurrentAvailability;
use crate::keymap::RuntimeKeymap;
use crate::render::renderable::Renderable;
use crate::slash_command::SlashCommand;
use crate::tui::test_support::make_test_tui;
use codex_app_server_protocol::ThreadCompactionThreshold;
use codex_app_server_protocol::ThreadContextReduction;
use codex_app_server_protocol::ThreadContextReductionOutcome;
use codex_app_server_protocol::ThreadContextSettingsOverrides;
use codex_app_server_protocol::ThreadContextSettingsReadResponse;
use codex_app_server_protocol::ThreadContextSettingsSnapshot;
use codex_app_server_protocol::ThreadContextSettingsValues;
use codex_app_server_protocol::ThreadContextSettingsView;
use codex_app_server_protocol::ThreadContextTokenBasis;
use codex_app_server_protocol::ThreadContextUsage;
use codex_app_server_protocol::ThreadShakeThreshold;
use codex_protocol::ThreadId;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use color_eyre::eyre::Result;
use crossterm::event::KeyCode;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::unbounded_channel;

const FIXED_NOW: i64 = 1_700_000_000;

fn render(view: &impl Renderable, width: u16) -> String {
    let area = Rect::new(
        /*x*/ 0,
        /*y*/ 0,
        width,
        view.desired_height(width),
    );
    let mut buffer = Buffer::empty(area);
    view.render(area, &mut buffer);
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn baseline_values() -> ThreadContextSettingsValues {
    ThreadContextSettingsValues {
        shake_threshold: ThreadShakeThreshold::Tokens { tokens: 160_000 },
        shake_cold_resume: true,
        shake_min_elidable_percent: 30,
        shake_min_savings_tokens: 4_000,
        compaction_threshold: ThreadCompactionThreshold::ModelDefault,
        compaction_scope: AutoCompactTokenLimitScope::Total,
        post_turn_compaction_percent: 0,
        child_reduction_enabled: true,
        child_reduction_threshold_tokens: 272_000,
    }
}

fn root_default_response() -> ThreadContextSettingsReadResponse {
    let baseline = baseline_values();
    ThreadContextSettingsReadResponse {
        applies_at: "next_uncaptured_request".to_string(),
        snapshot: ThreadContextSettingsSnapshot {
            published_revision: 1,
            captured_revision: Some(1),
            pending_next_request: false,
            policy: ThreadContextSettingsView {
                requested: ThreadContextSettingsOverrides::default(),
                baseline: baseline.clone(),
                effective: baseline,
                model: "gpt-5.6-sol".to_string(),
                model_provider_id: "openai".to_string(),
                resolved_context_window: Some(272_000),
                usable_context_window: Some(258_400),
                shake_threshold_tokens: Some(160_000),
                compaction_scope_token_limit: Some(244_800),
                inherited_child_default_tokens: None,
                inherited_child_active_cap: None,
            },
        },
        usage: Some(ThreadContextUsage {
            active_tokens: 80_000,
            basis: ThreadContextTokenBasis::Usage,
            last_reduction: Some(ThreadContextReduction {
                completed_at: FIXED_NOW - 120,
                before_tokens: 170_000,
                after_tokens: Some(80_000),
                outcome: ThreadContextReductionOutcome::Shaken,
            }),
            selected_model: Some("gpt-5.6-sol".to_string()),
            child_policy_enabled: None,
            child_active_cap_tokens: None,
            model_window_tokens: Some(272_000),
            observed_at: Some(FIXED_NOW - 15),
            provider_usage_at: Some(FIXED_NOW - 20),
            shake_watermark: Some(42),
        }),
    }
}

fn root_target() -> ContextTarget {
    ContextTarget {
        thread_id: ThreadId::new(),
        label: None,
        is_child: false,
    }
}

fn child_target() -> ContextTarget {
    ContextTarget {
        thread_id: ThreadId::new(),
        label: Some("/root/worker".to_string()),
        is_child: true,
    }
}

async fn next_context_event(rx: &mut UnboundedReceiver<AppEvent>) -> Event {
    loop {
        if let AppEvent::ContextSettings(event) = rx.recv().await.expect("open event channel") {
            return event;
        }
    }
}

#[test]
fn custom_threshold_and_numeric_parsers_match_backend_bounds() {
    assert_eq!(parse_shake_threshold("off"), Ok(ThreadShakeThreshold::Off));
    assert_eq!(
        parse_shake_threshold(" OFF "),
        Ok(ThreadShakeThreshold::Off)
    );
    assert_eq!(
        parse_shake_threshold("40%"),
        Ok(ThreadShakeThreshold::Percent { percent: 40 })
    );
    assert_eq!(
        parse_shake_threshold("50"),
        Ok(ThreadShakeThreshold::Percent { percent: 50 })
    );
    assert_eq!(
        parse_shake_threshold("160k"),
        Ok(ThreadShakeThreshold::Tokens { tokens: 160_000 })
    );
    assert_eq!(
        parse_shake_threshold("160,000"),
        Ok(ThreadShakeThreshold::Tokens { tokens: 160_000 })
    );
    assert_eq!(
        parse_shake_threshold("1.5m"),
        Ok(ThreadShakeThreshold::Tokens { tokens: 1_500_000 })
    );
    assert!(parse_shake_threshold("0").is_err());
    assert!(parse_shake_threshold("0%").is_err());
    assert!(parse_shake_threshold("101%").is_err());
    assert!(parse_shake_threshold("-50").is_err());
    assert!(parse_shake_threshold("").is_err());

    assert_eq!(
        parse_compaction_threshold("default"),
        Ok(ThreadCompactionThreshold::ModelDefault)
    );
    assert_eq!(
        parse_compaction_threshold("modelDefault"),
        Ok(ThreadCompactionThreshold::ModelDefault)
    );
    assert_eq!(
        parse_compaction_threshold("200k"),
        Ok(ThreadCompactionThreshold::Tokens { tokens: 200_000 })
    );
    assert!(parse_compaction_threshold("off").is_err());
    assert!(parse_compaction_threshold("50%").is_err());
    assert!(parse_compaction_threshold("0").is_err());

    assert_eq!(parse_post_turn_compaction_percent("off"), Ok(0));
    assert_eq!(parse_post_turn_compaction_percent("75%"), Ok(75));
    assert_eq!(parse_post_turn_compaction_percent("100"), Ok(100));
    assert!(parse_post_turn_compaction_percent("101").is_err());

    assert_eq!(parse_percent_0_to_100("0%", "min elidable"), Ok(0));
    assert_eq!(parse_percent_0_to_100("30", "min elidable"), Ok(30));
    assert!(parse_percent_0_to_100("105", "min elidable").is_err());

    assert_eq!(parse_nonnegative_tokens("0", "min savings"), Ok(0));
    assert_eq!(parse_nonnegative_tokens("4k", "min savings"), Ok(4_000));
    assert!(parse_nonnegative_tokens("-1", "min savings").is_err());

    assert_eq!(
        parse_positive_tokens("120k", "child threshold"),
        Ok(120_000)
    );
    assert!(parse_positive_tokens("0", "child threshold").is_err());
}

#[test]
fn snapshot_root_default_normal() {
    let (tx, _rx) = unbounded_channel();
    let keymap = RuntimeKeymap::default_list();
    let response = root_default_response();
    let params = main_view(
        /*session_id*/ 1,
        &root_target(),
        &response,
        &keymap,
        /*notice*/ None,
        Some(0),
        FIXED_NOW,
    );
    let view = ListSelectionView::new(params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!("root_default_normal", render(&view, /*width*/ 120));
}

#[test]
fn snapshot_root_default_narrow() {
    let (tx, _rx) = unbounded_channel();
    let keymap = RuntimeKeymap::default_list();
    let response = root_default_response();
    let params = main_view(
        /*session_id*/ 1,
        &root_target(),
        &response,
        &keymap,
        /*notice*/ None,
        Some(0),
        FIXED_NOW,
    );
    let view = ListSelectionView::new(params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!("root_default_narrow", render(&view, /*width*/ 50));
}

#[test]
fn snapshot_overridden_pending_next_request_and_body_scope() {
    let (tx, _rx) = unbounded_channel();
    let keymap = RuntimeKeymap::default_list();
    let mut response = root_default_response();
    response.snapshot.published_revision = 2;
    response.snapshot.captured_revision = Some(1);
    response.snapshot.pending_next_request = true;
    response.snapshot.policy.requested = ThreadContextSettingsOverrides {
        shake_threshold: Some(ThreadShakeThreshold::Percent { percent: 50 }),
        compaction_threshold: Some(ThreadCompactionThreshold::Tokens { tokens: 180_000 }),
        compaction_scope: Some(AutoCompactTokenLimitScope::BodyAfterPrefix),
        post_turn_compaction_percent: Some(75),
        ..Default::default()
    };
    response.snapshot.policy.effective.shake_threshold =
        ThreadShakeThreshold::Percent { percent: 50 };
    response.snapshot.policy.effective.compaction_threshold =
        ThreadCompactionThreshold::Tokens { tokens: 180_000 };
    response.snapshot.policy.effective.compaction_scope =
        AutoCompactTokenLimitScope::BodyAfterPrefix;
    response
        .snapshot
        .policy
        .effective
        .post_turn_compaction_percent = 75;
    response.snapshot.policy.shake_threshold_tokens = Some(136_000);
    response.snapshot.policy.compaction_scope_token_limit = Some(180_000);

    let params = main_view(
        /*session_id*/ 1,
        &root_target(),
        &response,
        &keymap,
        Some(
            "Set compaction scope to Body after prefix · pending next uncaptured request (rev 2, in-flight rev 1)"
                .to_string(),
        ),
        Some(5),
        FIXED_NOW,
    );
    let view = ListSelectionView::new(params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!(
        "override_pending_next_request",
        render(&view, /*width*/ 120)
    );
}

fn child_inherited_response() -> ThreadContextSettingsReadResponse {
    let mut response = root_default_response();
    response.snapshot.policy.shake_threshold_tokens = Some(120_000);
    response.snapshot.policy.compaction_scope_token_limit = Some(120_000);
    response.snapshot.policy.inherited_child_default_tokens = Some(200_000);
    response.snapshot.policy.inherited_child_active_cap = Some(120_000);
    response
        .snapshot
        .policy
        .effective
        .child_reduction_threshold_tokens = 120_000;
    response
        .snapshot
        .policy
        .baseline
        .child_reduction_threshold_tokens = 200_000;
    response
        .snapshot
        .policy
        .requested
        .child_reduction_threshold_tokens = Some(120_000);
    if let Some(usage) = response.usage.as_mut() {
        usage.child_policy_enabled = Some(true);
        usage.child_active_cap_tokens = Some(120_000);
    }
    response
}

#[test]
fn snapshot_child_inherited_policy_normal() {
    let (tx, _rx) = unbounded_channel();
    let keymap = RuntimeKeymap::default_list();
    let response = child_inherited_response();
    let params = main_view(
        /*session_id*/ 1,
        &child_target(),
        &response,
        &keymap,
        /*notice*/ None,
        Some(8),
        FIXED_NOW,
    );
    let view = ListSelectionView::new(params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!("child_inherited_normal", render(&view, /*width*/ 120));
}

#[test]
fn snapshot_child_inherited_policy_narrow() {
    let (tx, _rx) = unbounded_channel();
    let keymap = RuntimeKeymap::default_list();
    let response = child_inherited_response();
    let params = main_view(
        /*session_id*/ 1,
        &child_target(),
        &response,
        &keymap,
        /*notice*/ None,
        Some(8),
        FIXED_NOW,
    );
    let view = ListSelectionView::new(params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!("child_inherited_narrow", render(&view, /*width*/ 50));
}

#[test]
fn snapshot_usage_missing() {
    let keymap = RuntimeKeymap::default_list();
    let mut no_usage = root_default_response();
    no_usage.snapshot.published_revision = 0;
    no_usage.snapshot.captured_revision = None;
    no_usage.usage = None;
    let (tx, _rx) = unbounded_channel();
    let params = main_view(
        /*session_id*/ 1,
        &root_target(),
        &no_usage,
        &keymap,
        /*notice*/ None,
        Some(0),
        FIXED_NOW,
    );
    let view = ListSelectionView::new(params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!("usage_missing", render(&view, /*width*/ 120));
}

#[test]
fn snapshot_usage_stale_and_unknown() {
    let keymap = RuntimeKeymap::default_list();
    let mut stale_usage = root_default_response();
    stale_usage.snapshot.policy.resolved_context_window = None;
    stale_usage.snapshot.policy.usable_context_window = None;
    stale_usage.snapshot.policy.shake_threshold_tokens = None;
    stale_usage.snapshot.policy.compaction_scope_token_limit = None;
    stale_usage.usage = Some(ThreadContextUsage {
        active_tokens: 95_000,
        basis: ThreadContextTokenBasis::Estimate,
        last_reduction: Some(ThreadContextReduction {
            completed_at: FIXED_NOW - 7_200,
            before_tokens: 180_000,
            after_tokens: None,
            outcome: ThreadContextReductionOutcome::Failed,
        }),
        selected_model: Some("gpt-5.5".to_string()),
        child_policy_enabled: None,
        child_active_cap_tokens: None,
        model_window_tokens: Some(400_000),
        observed_at: Some(FIXED_NOW - 7_200),
        provider_usage_at: None,
        shake_watermark: None,
    });
    let (tx, _rx) = unbounded_channel();
    let params = main_view(
        /*session_id*/ 1,
        &root_target(),
        &stale_usage,
        &keymap,
        /*notice*/ None,
        Some(0),
        FIXED_NOW,
    );
    let view = ListSelectionView::new(params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!("usage_stale_and_unknown", render(&view, /*width*/ 120));
}

#[test]
fn snapshot_child_unloaded_error() {
    let keymap = RuntimeKeymap::default_list();
    let (tx, _rx) = unbounded_channel();
    let err_params = load_error_view(
        /*session_id*/ 1,
        &child_target(),
        "multi-agent v2 sub-agent 01950000-0000-7000-8000-000000000001 is not loaded; resume it through its owning parent before managing context settings".to_string(),
        &keymap,
    );
    let err_view = ListSelectionView::new(err_params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!("child_unloaded_error", render(&err_view, /*width*/ 100));
}

#[test]
fn snapshot_shake_threshold_subpicker() {
    let keymap = RuntimeKeymap::default_list();
    let response = root_default_response();
    let (tx, _rx) = unbounded_channel();
    let sub_params = subpicker_view(
        /*session_id*/ 1,
        &root_target(),
        &response,
        EditableField::ShakeThreshold,
        &keymap,
        /*selected_idx*/ 0,
    );
    let sub_view = ListSelectionView::new(sub_params, AppEventSender::new(tx), keymap);
    insta::assert_snapshot!(
        "shake_threshold_subpicker",
        render(&sub_view, /*width*/ 100)
    );
}

#[tokio::test]
async fn context_command_inspect_edit_reset_uses_shared_backend_without_starting_turns()
-> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let started = server.start_thread(app.chat_widget.config_ref()).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;

    // Open via /context slash command.
    app.chat_widget.dispatch_command(SlashCommand::Context);
    assert!(app.chat_widget.active_view_is(LOADING_VIEW_ID));
    let load_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, load_event);
    let loaded_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, loaded_event);
    assert!(app.chat_widget.active_view_is(MAIN_VIEW_ID));

    // Edit Auto-shake threshold (row 0) -> pick Off (shortcut '1' = index 0 in subpicker).
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let edit_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, edit_event);
    assert!(app.chat_widget.active_view_is(SUBPICKER_VIEW_ID));

    app.chat_widget.handle_key_event(KeyCode::Char('1').into());
    let update_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, update_event);
    let updated_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, updated_event);
    assert!(app.chat_widget.active_view_is(MAIN_VIEW_ID));

    // Verify backend persisted the override without starting any turn.
    let read_after_off = rpc::read_context_settings(&server.request_handle(), thread_id)
        .await
        .map_err(|err| color_eyre::eyre::eyre!(err))?;
    assert_eq!(
        read_after_off.snapshot.policy.requested.shake_threshold,
        Some(ThreadShakeThreshold::Off)
    );
    assert_eq!(
        read_after_off.snapshot.policy.effective.shake_threshold,
        ThreadShakeThreshold::Off
    );

    // Edit Compaction scope (row 5) -> pick Body after prefix (row 1 in subpicker).
    for _ in 0..5 {
        app.chat_widget.handle_key_event(KeyCode::Down.into());
    }
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let edit_scope = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, edit_scope);
    assert!(app.chat_widget.active_view_is(SUBPICKER_VIEW_ID));
    app.chat_widget.handle_key_event(KeyCode::Down.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let update_scope = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, update_scope);
    let updated_scope = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, updated_scope);

    let read_after_scope = rpc::read_context_settings(&server.request_handle(), thread_id)
        .await
        .map_err(|err| color_eyre::eyre::eyre!(err))?;
    assert_eq!(
        read_after_scope.snapshot.policy.effective.compaction_scope,
        AutoCompactTokenLimitScope::BodyAfterPrefix
    );

    // Edit Compaction threshold (row 4: 1 step up from row 5) -> choose Custom tokens… (last item).
    app.chat_widget.handle_key_event(KeyCode::Up.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let edit_compact = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, edit_compact);
    assert!(app.chat_widget.active_view_is(SUBPICKER_VIEW_ID));
    // Navigate to last item ("Custom tokens…"): 6 presets + 1 custom = index 6.
    for _ in 0..6 {
        app.chat_widget.handle_key_event(KeyCode::Down.into());
    }
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let prompt_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, prompt_event);
    // Replace initial "default" with "180k" and submit (paste avoids paste-burst buffering).
    for _ in 0..10 {
        app.chat_widget.handle_key_event(KeyCode::Backspace.into());
    }
    app.chat_widget.handle_paste("180k".to_string());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let apply_custom = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, apply_custom);
    let updated_custom = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, updated_custom);

    let read_after_custom = rpc::read_context_settings(&server.request_handle(), thread_id)
        .await
        .map_err(|err| color_eyre::eyre::eyre!(err))?;
    assert_eq!(
        read_after_custom
            .snapshot
            .policy
            .effective
            .compaction_threshold,
        ThreadCompactionThreshold::Tokens { tokens: 180_000 }
    );

    // Trigger Reset to defaults (row 9: 5 steps down from row 4).
    for _ in 0..5 {
        app.chat_widget.handle_key_event(KeyCode::Down.into());
    }
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let reset_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, reset_event);
    let reset_done = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, reset_done);

    let read_after_reset = rpc::read_context_settings(&server.request_handle(), thread_id)
        .await
        .map_err(|err| color_eyre::eyre::eyre!(err))?;
    assert_eq!(
        read_after_reset.snapshot.policy.requested,
        ThreadContextSettingsOverrides::default()
    );
    assert_eq!(
        read_after_reset.snapshot.policy.effective,
        read_after_reset.snapshot.policy.baseline
    );
    assert_eq!(read_after_reset.usage, None);

    // Verify no turns were started on the thread.
    let thread = server
        .thread_read(thread_id, /*include_turns*/ true)
        .await?;
    assert!(thread.turns.is_empty());

    // Verify /config -> ContextSettings opens the same /context flow.
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    let dismissed = next_context_event(&mut events).await;
    assert!(matches!(dismissed, Event::Dismissed { .. }));
    handle(&mut app, &mut tui, &server, dismissed);
    app.chat_widget.open_config_panel();
    let handoff = ConfigEditorHandoff::new(
        ConfigEditor::ContextSettings,
        crate::key_hint::plain(KeyCode::Enter),
    );
    handoff.mark_activation_inactive();
    app.chat_widget
        .open_config_editor(handoff, ResumeCurrentAvailability::Available);
    assert!(app.chat_widget.active_view_is(LOADING_VIEW_ID));
    let config_load = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, config_load);
    let config_loaded = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, config_loaded);
    assert!(app.chat_widget.active_view_is(MAIN_VIEW_ID));

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn context_command_allowed_on_parent_owned_child_and_handles_missing_or_offline_errors()
-> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;

    // Viewing a parent-owned spawned child thread must allow `/context` in the composer.
    let child_id = ThreadId::new();
    let root_id = ThreadId::new();
    app.bind_task_root(root_id);
    app.upsert_agent_picker_thread(
        child_id,
        Some("Worker".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    app.agents_mut()
        .set_agent_path(child_id, Some("/root/worker".to_string()));
    app.configure_test_session_quiet(test_thread_session(child_id, app.config.cwd.to_path_buf()));
    app.chat_widget.set_parent_owned_thread();

    app.chat_widget.apply_external_edit("/context".to_string());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(app.chat_widget.active_view_is(LOADING_VIEW_ID));

    // Reading an unknown/unloaded child thread renders a clean error view without panicking.
    let load_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, load_event);
    let loaded_event = next_context_event(&mut events).await;
    assert!(matches!(
        &loaded_event,
        Event::Loaded { result: Err(_), .. }
    ));
    handle(&mut app, &mut tui, &server, loaded_event);
    assert!(app.chat_widget.active_view_is(MAIN_VIEW_ID));

    // Dismissing while loading ignores late responses.
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    let dismissed = next_context_event(&mut events).await;
    assert!(matches!(dismissed, Event::Dismissed { .. }));
    handle(&mut app, &mut tui, &server, dismissed);
    app.chat_widget.dispatch_command(SlashCommand::Context);
    let load_event = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, load_event);
    let late_loaded = next_context_event(&mut events).await;
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    handle(&mut app, &mut tui, &server, late_loaded);
    assert!(!app.chat_widget.active_view_is(MAIN_VIEW_ID));

    // Offline state produces a clear reconnect error instead of hanging.
    app.reconnect.offline = true;
    app.chat_widget.dispatch_command(SlashCommand::Context);
    let offline_load = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, offline_load);
    let offline_loaded = next_context_event(&mut events).await;
    assert!(matches!(
        &offline_loaded,
        Event::Loaded {
            result: Err(msg),
            ..
        } if msg.contains("Reconnect")
    ));
    handle(&mut app, &mut tui, &server, offline_loaded);
    assert!(app.chat_widget.active_view_is(MAIN_VIEW_ID));

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn thread_settings_updated_refresh_during_in_flight_update_does_not_cancel_or_drop_update()
-> Result<()> {
    use crate::chatwidget::tests::helpers::render_bottom_popup;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let started = server.start_thread(app.chat_widget.config_ref()).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;

    // Open `/context` and complete initial load.
    app.chat_widget.dispatch_command(SlashCommand::Context);
    let load = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, load);
    let loaded = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, loaded);
    assert!(app.chat_widget.active_view_is(MAIN_VIEW_ID));

    // Toggle Auto-shake cold resume (row 1) -> emits `Event::Update` and starts RPC in flight.
    let session_cancel = app
        .context_settings_session
        .as_ref()
        .expect("active context settings session")
        .cancel
        .subscribe();
    app.chat_widget.handle_key_event(KeyCode::Down.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let update = next_context_event(&mut events).await;
    assert!(matches!(update, Event::Update { .. }));
    handle(&mut app, &mut tui, &server, update);

    // Simulate a `ServerNotification::ThreadSettingsUpdated` arriving while `Event::Update`
    // is in flight: trigger `Event::RefreshActive` -> `Event::RefreshedActive`, replacing
    // `MAIN_VIEW_ID` before `Event::Updated` is processed.
    handle(
        &mut app,
        &mut tui,
        &server,
        Event::RefreshActive { thread_id },
    );

    let mut got_updated = None;
    let mut got_refreshed = None;
    while got_updated.is_none() || got_refreshed.is_none() {
        match next_context_event(&mut events).await {
            ev @ Event::Updated { .. } => got_updated = Some(ev),
            ev @ Event::RefreshedActive { .. } => got_refreshed = Some(ev),
            other => panic!("unexpected context settings event: {other:?}"),
        }
    }

    // Deliver `RefreshedActive` FIRST (re-rendering `MAIN_VIEW_ID` while update completes).
    // Replacing `MAIN_VIEW_ID` must NOT cancel the open session's cancellation channel.
    let Event::RefreshedActive {
        session_id,
        seq,
        backend,
        result: Ok(mut refreshed_response),
        ..
    } = got_refreshed.unwrap()
    else {
        panic!("expected Ok(RefreshedActive)");
    };
    refreshed_response.snapshot.published_revision = refreshed_response
        .snapshot
        .published_revision
        .max(/*other*/ 1);
    handle(
        &mut app,
        &mut tui,
        &server,
        Event::RefreshedActive {
            session_id,
            seq,
            backend,
            thread_id,
            result: Ok(refreshed_response),
        },
    );
    assert!(
        matches!(session_cancel.has_changed(), Ok(false)),
        "replacing MAIN_VIEW_ID on RefreshActive must not cancel the session"
    );

    // Now deliver `Updated` — it must NOT be cancelled or dropped, and must render the notice.
    handle(&mut app, &mut tui, &server, got_updated.unwrap());
    assert!(app.chat_widget.active_view_is(MAIN_VIEW_ID));
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    assert!(
        rendered.contains("Turned auto-shake cold resume off"),
        "expected confirmation notice to survive concurrent refresh:\n{rendered}"
    );

    // Also verify explicit user Esc cancels the session cleanly.
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    let dismissed = next_context_event(&mut events).await;
    assert!(matches!(dismissed, Event::Dismissed { .. }));
    handle(&mut app, &mut tui, &server, dismissed);
    assert!(app.context_settings_session.is_none());
    assert!(!matches!(session_cancel.has_changed(), Ok(false)));

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stale_refreshed_active_does_not_overwrite_newer_updated_state_or_notice() -> Result<()> {
    use crate::chatwidget::tests::helpers::render_bottom_popup;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let started = server.start_thread(app.chat_widget.config_ref()).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;

    // Open `/context`.
    app.chat_widget.dispatch_command(SlashCommand::Context);
    let load = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, load);
    let loaded = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, loaded);

    // Start a passive refresh BEFORE the user edits (captures rev 0).
    handle(
        &mut app,
        &mut tui,
        &server,
        Event::RefreshActive { thread_id },
    );
    let stale_refresh = next_context_event(&mut events).await;
    let Event::RefreshedActive {
        session_id,
        seq: stale_seq,
        backend,
        result: Ok(stale_response),
        ..
    } = stale_refresh
    else {
        panic!("expected Ok(RefreshedActive)");
    };

    // Now perform an edit -> advances revision and renders confirmation notice.
    app.chat_widget.handle_key_event(KeyCode::Down.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let update = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, update);
    let updated = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, updated);

    let after_update = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    assert!(
        after_update.contains("Turned auto-shake cold resume off"),
        "expected confirmation notice after update:\n{after_update}"
    );
    assert!(
        after_update.contains("Off (override)"),
        "expected updated override value:\n{after_update}"
    );

    // Deliver the earlier, slower `RefreshedActive` AFTER `Event::Updated` rendered.
    handle(
        &mut app,
        &mut tui,
        &server,
        Event::RefreshedActive {
            session_id,
            seq: stale_seq,
            backend,
            thread_id,
            result: Ok(stale_response.clone()),
        },
    );

    // Also deliver a synthetic `RefreshedActive` with a higher seq but an older `published_revision`.
    handle(
        &mut app,
        &mut tui,
        &server,
        Event::RefreshedActive {
            session_id,
            seq: stale_seq + 100,
            backend,
            thread_id,
            result: Ok(stale_response),
        },
    );

    // Neither stale refresh may overwrite the newer state or clobber the confirmation notice.
    let after_stale = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    assert!(
        after_stale.contains("Turned auto-shake cold resume off"),
        "stale refresh clobbered confirmation notice:\n{after_stale}"
    );
    assert!(
        after_stale.contains("Off (override)"),
        "stale refresh overwrote newer override:\n{after_stale}"
    );

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn update_error_keeps_main_view_open_with_prior_snapshot_and_notes_uncertain_readback()
-> Result<()> {
    use crate::chatwidget::tests::helpers::render_bottom_popup;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let started = server.start_thread(app.chat_widget.config_ref()).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;

    // Open `/context` and load initial snapshot.
    app.chat_widget.dispatch_command(SlashCommand::Context);
    let load = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, load);
    let loaded = next_context_event(&mut events).await;
    handle(&mut app, &mut tui, &server, loaded);
    let session_id = app
        .context_settings_session
        .as_ref()
        .expect("active session")
        .session_id;

    // Simulate a follow-up read failure after the update RPC succeeded.
    handle(
        &mut app,
        &mut tui,
        &server,
        Event::Updated {
            session_id,
            seq: 1,
            backend: server.backend_id(),
            thread_id,
            result: Err(rpc::UpdateError::ReadAfterUpdateFailed(
                "transport closed".to_string(),
            )),
            summary: "Set auto-shake threshold to Off".to_string(),
            selected_idx: 0,
        },
    );
    assert!(app.chat_widget.active_view_is(MAIN_VIEW_ID));
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    assert!(
        rendered.contains(
            "Update may have applied, but refreshing context settings failed: transport closed"
        ),
        "expected uncertain-readback notice:\n{rendered}"
    );
    assert!(
        rendered.contains("Auto-shake threshold"),
        "expected main settings view to remain interactive instead of dead-end Back view:\n{rendered}"
    );

    server.shutdown().await?;
    Ok(())
}
