use super::*;
use crate::app::session_lifecycle::FreshSessionStart;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::multi_agents::AgentPickerContextUsage;
use crate::multi_agents::AgentPickerThreadEntry;
use codex_protocol::models::MessagePhase;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn child_notifications_cache_last_context_and_final_response_while_hidden() -> Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    app.upsert_agent_picker_thread(
        thread_id,
        Some("Review".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );

    let mut usage_notification = token_usage_notification(thread_id, "turn-1", Some(/*value*/ 100));
    let ServerNotification::ThreadTokenUsageUpdated(usage) = &mut usage_notification else {
        unreachable!();
    };
    usage.token_usage.total.total_tokens = 900;
    usage.token_usage.last.total_tokens = 0;
    app.enqueue_thread_notification(thread_id, usage_notification)
        .await?;
    assert_eq!(
        app.agents()
            .picker_details(&thread_id)
            .and_then(|details| details.context_usage.as_ref()),
        Some(&AgentPickerContextUsage {
            last_tokens: 0,
            model_context_window: Some(/*value*/ 100),
        })
    );

    let mut completed_notification =
        turn_completed_notification(thread_id, "turn-1", TurnStatus::Completed);
    let ServerNotification::TurnCompleted(completed) = &mut completed_notification else {
        unreachable!();
    };
    completed.turn.items = vec![
        ThreadItem::untimed(ThreadItemPayload::AgentMessage {
            file_environment: None,
            moderation: None,
            id: "answer".to_string(),
            text: "  review\n complete  ".to_string(),
            phase: Some(MessagePhase::FinalAnswer),
            memory_citation: None,
            delivery: None,
            questions: None,
        }),
        ThreadItem::untimed(ThreadItemPayload::AgentMessage {
            file_environment: None,
            moderation: None,
            id: "commentary".to_string(),
            text: "still working".to_string(),
            phase: Some(MessagePhase::Commentary),
            memory_citation: None,
            delivery: None,
            questions: None,
        }),
    ];
    app.enqueue_thread_notification(thread_id, completed_notification)
        .await?;

    let details = app.agents().picker_details(&thread_id).unwrap();
    assert_eq!(details.response_preview.as_deref(), Some("review complete"));
    assert_eq!(details.context_usage.as_ref().unwrap().last_tokens, 0);
    assert_eq!(
        app.agents().get(&thread_id),
        Some(&AgentPickerThreadEntry {
            agent_nickname: Some("Review".to_string()),
            agent_role: Some("worker".to_string()),
            agent_path: None,
            is_running: false,
            is_closed: false,
        })
    );

    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ThreadReverted(codex_app_server_protocol::ThreadRevertedNotification {
            thread_id: thread_id.to_string(),
        }),
    )
    .await?;
    let details = app.agents().picker_details(&thread_id).unwrap();
    assert_eq!(details.response_preview, None);
    assert_eq!(details.context_usage, None);
    assert_eq!(details.context_snapshot, None);
    Ok(())
}

#[tokio::test]
async fn hidden_completion_and_token_updates_do_not_schedule_preview_reads() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let root_id = ThreadId::new();
    let child_id = ThreadId::new();
    app.bind_task_root(root_id);
    app.upsert_agent_picker_thread(
        child_id,
        /*agent_nickname*/ None,
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);
    app.chat_widget.show_selection_view(SelectionViewParams {
        view_id: Some("covering-picker"),
        ..Default::default()
    });
    assert!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker")
            .is_some()
    );
    assert_eq!(app.chat_widget.active_view_id(), Some("covering-picker"));

    app.enqueue_thread_notification(
        child_id,
        token_usage_notification(child_id, "turn-1", Some(/*value*/ 100)),
    )
    .await?;
    app.enqueue_thread_notification(
        child_id,
        turn_completed_notification(child_id, "turn-1", TurnStatus::Completed),
    )
    .await?;

    assert!(matches!(
        app_event_rx.try_recv(),
        Ok(AppEvent::AgentPickerPendingJobsNeeded(id)) if id == child_id
    ));
    assert!(app_event_rx.try_recv().is_err());
    assert!(
        app.agents()
            .picker_details(&child_id)
            .is_some_and(|details| details.response_preview.is_none())
    );
    Ok(())
}

#[tokio::test]
async fn visible_picker_refreshes_a_nonselected_child_row_in_place() -> Result<()> {
    let mut app = make_test_app().await;
    let selected_id = ThreadId::from_u128(/*value*/ 10);
    let changed_id = ThreadId::from_u128(/*value*/ 11);
    app.bind_thread_view(Some(selected_id));
    for (thread_id, name) in [(selected_id, "Selected"), (changed_id, "Other")] {
        app.upsert_agent_picker_thread(
            thread_id,
            Some(name.to_string()),
            Some("worker".to_string()),
            /*is_closed*/ false,
        );
    }
    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    let before = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(before.contains("Selected") && before.contains("Other"));
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(/*value*/ 1)
    );

    let mut usage_notification =
        token_usage_notification(changed_id, "turn-2", Some(/*value*/ 100));
    let ServerNotification::ThreadTokenUsageUpdated(usage) = &mut usage_notification else {
        unreachable!();
    };
    usage.token_usage.total.total_tokens = 900;
    usage.token_usage.last.total_tokens = 42;
    app.enqueue_thread_notification(changed_id, usage_notification)
        .await?;

    let after = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(after.contains("context 42 / 100 (42%)"));
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(/*value*/ 1)
    );
    assert!(after.contains("Selected") && after.contains("Other"));
    assert!(after.contains("context 42 / 100 (42%)"));

    let mut compacted_usage = token_usage_notification(changed_id, "turn-2", Some(/*value*/ 100));
    let ServerNotification::ThreadTokenUsageUpdated(usage) = &mut compacted_usage else {
        unreachable!();
    };
    usage.token_usage.total.total_tokens = 1_500;
    usage.token_usage.last.total_tokens = 12;
    usage.context_usage = Some(codex_app_server_protocol::ThreadContextUsage {
        active_tokens: 12,
        basis: codex_app_server_protocol::ThreadContextTokenBasis::Estimate,
        last_reduction: None,
        selected_model: None,
        child_policy_enabled: Some(/*value*/ true),
        child_active_cap_tokens: Some(/*value*/ 50),
        model_window_tokens: Some(/*value*/ 100),
        observed_at: None,
        provider_usage_at: None,
        shake_watermark: None,
    });
    app.enqueue_thread_notification(changed_id, compacted_usage)
        .await?;
    let after_compaction = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(after_compaction.contains("context 12 · cap 50 · window 100"));
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(/*value*/ 1)
    );
    Ok(())
}

#[tokio::test]
async fn child_failure_and_close_update_picker_status() -> Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    app.upsert_agent_picker_thread(
        thread_id,
        /*agent_nickname*/ None,
        Some("worker".to_string()),
        /*is_closed*/ false,
    );

    app.enqueue_thread_notification(thread_id, turn_started_notification(thread_id, "turn-1"))
        .await?;
    assert!(app.agents().get(&thread_id).unwrap().is_running);

    app.enqueue_thread_notification(
        thread_id,
        turn_completed_notification(thread_id, "turn-1", TurnStatus::Failed),
    )
    .await?;
    assert!(!app.agents().get(&thread_id).unwrap().is_running);
    assert!(app.agents().picker_details(&thread_id).unwrap().is_error);

    app.enqueue_thread_notification(thread_id, thread_closed_notification(thread_id))
        .await?;
    assert!(app.agents().get(&thread_id).unwrap().is_closed);
    assert!(!app.agents().picker_details(&thread_id).unwrap().is_error);
    Ok(())
}

#[tokio::test]
async fn not_loaded_status_does_not_close_a_live_picker_thread() -> Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    app.upsert_agent_picker_thread(
        thread_id,
        /*agent_nickname*/ None,
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    app.ensure_thread_channel(thread_id);

    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ThreadStatusChanged(
            codex_app_server_protocol::ThreadStatusChangedNotification {
                thread_id: thread_id.to_string(),
                status: codex_app_server_protocol::ThreadStatus::NotLoaded,
            },
        ),
    )
    .await?;

    assert!(!app.agents().get(&thread_id).unwrap().is_closed);
    Ok(())
}

#[tokio::test]
async fn picker_rows_show_status_context_and_preview_at_normal_and_narrow_widths() -> Result<()> {
    let mut app = make_test_app().await;
    let idle_id = ThreadId::from_u128(/*value*/ 1);
    let running_id = ThreadId::from_u128(/*value*/ 2);
    let closed_id = ThreadId::from_u128(/*value*/ 4);
    let error_id = ThreadId::from_u128(/*value*/ 5);
    app.bind_task_root(ThreadId::from_u128(/*value*/ 3));
    app.bind_thread_view(Some(idle_id));
    app.upsert_agent_picker_thread(
        idle_id,
        Some("Planner".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    app.agents_mut().set_context_usage(
        idle_id,
        Some(AgentPickerContextUsage {
            last_tokens: 4_800,
            model_context_window: Some(/*value*/ 32_000),
        }),
    );
    app.agents_mut().set_response_preview(
        idle_id,
        Some("Finished the dependency review and recorded the recommendation.".to_string()),
    );
    app.upsert_agent_picker_thread(
        running_id,
        Some("Tests".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    app.agents_mut().mark_running(running_id);
    app.agents_mut().set_agent_path(
        running_id,
        Some("/agents/review/long-running-test-agent".to_string()),
    );
    app.upsert_agent_picker_thread(
        closed_id,
        Some("Closed".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ true,
    );
    app.upsert_agent_picker_thread(
        error_id,
        Some("Error".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    app.agents_mut().set_error(error_id, /*is_error*/ true);
    app.upsert_agent_picker_thread(
        ThreadId::from_u128(/*value*/ 3),
        /*agent_nickname*/ None,
        /*agent_role*/ None,
        /*is_closed*/ false,
    );
    app.upsert_agent_picker_thread(
        ThreadId::from_u128(/*value*/ 6),
        /*agent_nickname*/ None,
        /*agent_role*/ None,
        /*is_closed*/ false,
    );

    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);

    insta::assert_snapshot!(
        "agent_picker_normal_width",
        render_bottom_popup(&app.chat_widget, /*width*/ 96)
    );
    insta::assert_snapshot!(
        "agent_picker_narrow_width",
        render_bottom_popup(&app.chat_widget, /*width*/ 48)
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('/')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('p')));
    insta::assert_snapshot!(
        "agent_picker_search_normal_width",
        render_bottom_popup(&app.chat_widget, /*width*/ 96)
    );
    insta::assert_snapshot!(
        "agent_picker_search_narrow_width",
        render_bottom_popup(&app.chat_widget, /*width*/ 48)
    );
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    insta::assert_snapshot!(
        "agent_picker_search_cleared",
        render_bottom_popup(&app.chat_widget, /*width*/ 96)
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('t')));
    assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 96).contains("Planner"));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));
    let narrow = render_bottom_popup(&app.chat_widget, /*width*/ 48);
    for status in ["checking", "mid-turn", "closed", "error"] {
        assert!(narrow.contains(status), "narrow picker omitted {status}");
    }
    Ok(())
}

#[tokio::test]
async fn archives_reconcile_visibility_without_forgetting_closed_history() -> Result<()> {
    use super::super::agent_navigation::AgentPickerThreadVisibility;
    use crate::app_event::AgentPickerThreadRefresh;
    let mut app = make_test_app().await;
    let app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let root = ThreadId::new();
    let child = ThreadId::new();
    app.bind_task_root(root);
    for id in [root, child] {
        app.upsert_agent_picker_thread(
            id,
            Some("worker".into()),
            /*agent_role*/ None,
            /*is_closed*/ false,
        );
    }
    app.ensure_thread_channel(child);
    app.enqueue_thread_notification(child, thread_closed_notification(child))
        .await?;
    assert_eq!(app.agents().visible_threads().len(), 2);
    let request_id = app.agents_mut().begin_picker_refresh(root).unwrap();
    app.apply_agent_picker_thread_refresh(
        &app_server,
        root,
        request_id,
        app.agents().status_revision_snapshot(),
        Ok(AgentPickerThreadRefresh {
            threads: vec![],
            archived_threads: std::collections::HashMap::from([(child, Default::default())]),
        }),
    );
    assert_eq!(app.agents().visible_threads().len(), 1);
    assert_eq!(
        app.threads.thread_event_channels[&child].attachment(),
        ThreadEventAttachment::ReplayOnly
    );
    app.agents_mut()
        .record_sub_agent_activity(SubAgentActivityDisplay {
            thread_id: child,
            agent_path: "/root/late".into(),
            is_running_hint: true,
        });
    assert_eq!(app.agents().visible_threads().len(), 1);
    app.handle_agent_picker_visibility_notification(
        &app_server,
        &ServerNotification::ThreadUnarchived(
            codex_app_server_protocol::ThreadUnarchivedNotification {
                thread_id: child.to_string(),
            },
        ),
    );
    assert_eq!(app.agents().visible_threads().len(), 2);
    let request_id = app.agents_mut().begin_picker_refresh(root).unwrap();
    app.handle_agent_picker_visibility_notification(
        &app_server,
        &ServerNotification::ThreadArchived(
            codex_app_server_protocol::ThreadArchivedNotification {
                thread_id: child.to_string(),
            },
        ),
    );
    // An older archive listing must not hide an intervening unarchive notification.
    app.set_agent_picker_thread_visibility(child, AgentPickerThreadVisibility::Visible);
    app.apply_agent_picker_thread_refresh(
        &app_server,
        root,
        request_id,
        app.agents().status_revision_snapshot(),
        Ok(AgentPickerThreadRefresh {
            threads: vec![],
            archived_threads: std::collections::HashMap::from([(child, Default::default())]),
        }),
    );
    assert_eq!(app.agents().visible_threads().len(), 2);
    assert_eq!(
        app.agents()
            .adjacent_thread_id(Some(root), AgentNavigationDirection::Next),
        Some(child)
    );
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn picker_main_shortcut_and_close_keys_respect_search_mode() -> Result<()> {
    for close_key in [
        KeyEvent::from(KeyCode::Char('x')),
        KeyEvent::from(KeyCode::Char('X')),
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::SHIFT),
    ] {
        let (mut app, mut rx, _) = make_test_app_with_channels().await;
        let root = ThreadId::from_u128(/*value*/ 3);
        let child = ThreadId::from_u128(/*value*/ 1);
        app.bind_task_root(root);
        app.bind_thread_view(Some(child));
        // Main must be row one even when first discovered after a child.
        for id in [child, root] {
            app.upsert_agent_picker_thread(
                id, /*agent_nickname*/ None, /*agent_role*/ None,
                /*is_closed*/ false,
            );
        }
        let params = app.agent_picker_selection_view_params(/*selected*/ None);
        app.chat_widget.show_selection_view(params);
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Char('/')));
        app.chat_widget.handle_key_event(close_key);
        assert!(rx.try_recv().is_err());
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Esc));
        app.chat_widget.handle_key_event(close_key);
        assert!(matches!(rx.try_recv(), Ok(AppEvent::CloseAgentThread(id)) if id == child));
        let params = app.agent_picker_selection_view_params(Some(/*value*/ 0));
        app.chat_widget.show_selection_view(params);
        app.chat_widget.handle_key_event(close_key);
        assert!(rx.try_recv().is_err(), "Main must never be closable");
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Char('1')));
        assert!(matches!(rx.try_recv(), Ok(AppEvent::SelectAgentThread(id)) if id == root));
        let params = app.agent_picker_selection_view_params(Some(/*value*/ 0));
        app.chat_widget.show_selection_view(params);
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Char('2')));
        assert!(matches!(rx.try_recv(), Ok(AppEvent::SelectAgentThread(id)) if id == child));
    }
    Ok(())
}

#[tokio::test]
async fn agent_word_motion_shortcuts_switch_empty_drafts_with_any_keyboard_protocol() -> Result<()>
{
    for enhanced_keys_supported in [false, true] {
        let mut app = make_test_app().await;
        app.enhanced_keys_supported = enhanced_keys_supported;
        let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        app.start_fresh_session(
            &mut tui,
            &mut server,
            FreshSessionStart::PreserveCurrentView(None),
            /*initial_user_message*/ None,
            /*new_thread_name*/ None,
        )
        .await;
        let root = app.chat_widget.thread_id().unwrap();
        let child_session = server.start_thread(&app.config).await?.session;
        let child = child_session.thread_id;
        app.threads.thread_event_channels.insert(
            child,
            ThreadEventChannel::new_with_session(/*capacity*/ 4, child_session, Vec::new()),
        );
        app.upsert_agent_picker_thread(
            child, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
        );
        for (key, expected) in [('f', child), ('b', root)] {
            app.handle_tui_event(
                &mut tui,
                &mut server,
                TuiEvent::Key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT)),
            )
            .await?;
            assert_eq!(app.active_thread_id(), Some(expected));
        }
        app.chat_widget.insert_str("one two");
        app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT)),
        )
        .await?;
        app.chat_widget.insert_str("!");
        assert_eq!(app.active_thread_id(), Some(root));
        assert_eq!(app.chat_widget.composer_text_with_pending(), "one !two");
        app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT)),
        )
        .await?;
        app.chat_widget.insert_str("?");
        assert_eq!(app.active_thread_id(), Some(root));
        assert_eq!(app.chat_widget.composer_text_with_pending(), "one !two?");
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn hidden_terminal_snapshot_without_counters_updates_picker_without_requests() -> Result<()> {
    use codex_app_server_protocol::ThreadContextReduction;
    use codex_app_server_protocol::ThreadContextReductionOutcome;
    use codex_app_server_protocol::ThreadContextTokenBasis;
    use codex_app_server_protocol::ThreadContextUsage;
    let (mut app, mut app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    let child_id = ThreadId::from_u128(/*value*/ 17);
    app.upsert_agent_picker_thread(
        child_id,
        Some("Policy".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    let captured_at = chrono::Utc::now().timestamp();
    let snapshot = ThreadContextUsage {
        active_tokens: 120_000,
        basis: ThreadContextTokenBasis::Usage,
        last_reduction: Some(ThreadContextReduction {
            completed_at: captured_at - 3600,
            before_tokens: 120_000,
            after_tokens: None,
            outcome: ThreadContextReductionOutcome::Failed,
        }),
        selected_model: Some("gpt-6-luna".to_string()),
        child_policy_enabled: Some(/*value*/ true),
        child_active_cap_tokens: Some(/*value*/ 100_000),
        model_window_tokens: Some(/*value*/ 272_000),
        observed_at: Some(captured_at - 7200),
        provider_usage_at: Some(captured_at - 86400),
        shake_watermark: Some(/*value*/ 42),
    };
    let mut notification = turn_completed_notification(child_id, "first", TurnStatus::Failed);
    let ServerNotification::TurnCompleted(completed) = &mut notification else {
        unreachable!()
    };
    completed.context_usage = Some(snapshot.clone());
    app.enqueue_thread_notification(child_id, notification)
        .await?;
    let details = app.agents().picker_details(&child_id).unwrap();
    assert_eq!(details.context_snapshot.as_ref(), Some(&snapshot));
    assert_eq!(details.context_usage, None);
    assert!(app_event_rx.try_recv().is_err());
    assert!(op_rx.try_recv().is_err());
    app.upsert_agent_picker_thread(
        ThreadId::from_u128(/*value*/ 18),
        Some("Other".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);
    insta::assert_snapshot!(
        "agent_picker_context_policy",
        render_bottom_popup(&app.chat_widget, /*width*/ 160)
    );
    insta::assert_snapshot!(
        "agent_picker_context_policy_narrow",
        render_bottom_popup(&app.chat_widget, /*width*/ 64)
    );
    let full = render_bottom_popup(&app.chat_widget, /*width*/ 160);
    assert!(full.contains("snapshot 2h ago"));
    assert!(full.contains("provider 1d ago"));
    assert!(full.contains("failed 120K→? (1h ago)"));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Down));
    insta::assert_snapshot!(
        "agent_picker_context_other_selected",
        render_bottom_popup(&app.chat_widget, /*width*/ 160)
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('/')));
    for key in ['p', 'o', 'l'] {
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Char(key)));
    }
    let filtered = render_bottom_popup(&app.chat_widget, /*width*/ 160);
    assert!(filtered.contains("failed 120K→? (1h ago)"));
    assert!(app_event_rx.try_recv().is_err());
    assert!(op_rx.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn idle_picker_rows_show_pending_jobs_once_listed() -> Result<()> {
    let mut app = make_test_app().await;
    let root = ThreadId::from_u128(/*value*/ 10);
    let waiting = ThreadId::from_u128(/*value*/ 11);
    let delivered = ThreadId::from_u128(/*value*/ 12);
    let unlisted = ThreadId::from_u128(/*value*/ 13);
    let running = ThreadId::from_u128(/*value*/ 14);
    app.bind_task_root(root);
    app.bind_thread_view(Some(delivered));
    for (id, name) in [
        (root, None),
        (waiting, Some("Builder")),
        (delivered, Some("Reviewer")),
        (unlisted, Some("Scout")),
        (running, Some("Tests")),
    ] {
        app.upsert_agent_picker_thread(
            id,
            name.map(str::to_string),
            Some("worker".to_string()),
            /*is_closed*/ false,
        );
    }
    let job = |command: &str, finished: bool| crate::multi_agents::AgentPendingJob {
        command: command.to_string(),
        started_at: 1,
        finished,
        wakes_owner: true,
    };
    app.agents_mut().set_pending_jobs(root, Some(Vec::new()));
    app.agents_mut().set_pending_jobs(
        waiting,
        Some(vec![
            job("agent-job -- cargo build", /*finished*/ false),
            job("wait-for-build -- just test", /*finished*/ false),
        ]),
    );
    app.agents_mut()
        .set_pending_jobs(delivered, Some(vec![job("sleep 5", /*finished*/ true)]));
    app.agents_mut()
        .set_pending_jobs(running, Some(vec![job("npm run dev", /*finished*/ false)]));
    app.agents_mut().mark_running(running);

    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);
    insta::assert_snapshot!(
        "agent_picker_pending_jobs",
        render_bottom_popup(&app.chat_widget, /*width*/ 96)
    );

    let request = app.agents_mut().begin_pending_jobs_request(delivered);
    // A new turn invalidates requests that could still list already consumed results.
    app.cache_agent_picker_notification(delivered, &turn_started_notification(delivered, "turn-2"));
    assert_eq!(
        app.agents()
            .picker_details(&delivered)
            .and_then(|details| details.pending_jobs.clone()),
        None
    );

    // A list that was in flight when the turn started must not restore the consumed jobs.
    app.agents_mut().mark_running(delivered);
    app.apply_agent_picker_pending_jobs(
        root,
        vec![(
            delivered,
            request,
            Ok(vec![job("sleep 5", /*finished*/ true)]),
        )],
    );
    assert_eq!(
        app.agents()
            .picker_details(&delivered)
            .and_then(|details| details.pending_jobs.clone()),
        None
    );
    Ok(())
}

/// Renders the chat widget anchored to the bottom of a fixed-size terminal, as the inline
/// viewport does, returning the viewport height and the painted rows.
fn render_in_terminal(chat: &ChatWidget, width: u16, height: u16) -> (u16, Vec<String>) {
    let viewport = chat.desired_height(width).min(height);
    let terminal = ratatui::layout::Rect::new(0, 0, width, height);
    let mut buf = ratatui::buffer::Buffer::empty(terminal);
    chat.render(
        ratatui::layout::Rect::new(0, height - viewport, width, viewport),
        &mut buf,
    );
    let rows = (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();
    (viewport, rows)
}

#[tokio::test]
async fn picker_height_stays_fixed_while_selection_moves_through_many_agents() -> Result<()> {
    const WIDTH: u16 = 100;
    const HEIGHT: u16 = 32;
    let mut app = make_test_app().await;
    let root = ThreadId::from_u128(/*value*/ 100);
    app.bind_task_root(root);
    app.bind_thread_view(Some(root));
    app.upsert_agent_picker_thread(
        root,
        /*agent_nickname*/ None,
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    let job = |command: String| crate::multi_agents::AgentPendingJob {
        command,
        started_at: 1,
        finished: true,
        wakes_owner: true,
    };
    let mut with_jobs = Vec::new();
    for n in 1..60_u128 {
        let id = ThreadId::from_u128(100 + n);
        app.upsert_agent_picker_thread(
            id,
            Some(format!("Agent {n:02}")),
            Some("worker".to_string()),
            /*is_closed*/ false,
        );
        // Only some rows have pending jobs, in varying numbers; one has more than fit.
        let count = match n {
            29 => 12,
            n if n % 7 == 0 => (n / 7 % 3 + 1) as usize,
            _ => continue,
        };
        app.agents_mut().set_pending_jobs(
            id,
            Some(
                (0..count)
                    .map(|k| job(format!("agent-job -- cargo test -p crate-{n}-{k}")))
                    .collect(),
            ),
        );
        with_jobs.push(n);
    }
    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);

    let title_row = |rows: &[String]| rows.iter().position(|row| row.trim() == "Subagents");
    // The narrow width wraps the main row's footer hint differently from subagent rows.
    let widths = [WIDTH, 70];
    let initial = widths.map(|width| {
        let (height, rows) = render_in_terminal(&app.chat_widget, width, HEIGHT);
        let title = title_row(&rows);
        assert!(
            title.is_some(),
            "picker title not rendered:\n{}",
            rows.join("\n")
        );
        assert!(height < HEIGHT, "picker should fit in the terminal");
        (height, title)
    });

    let mut snapshot = None;
    let mut saw_overflow = false;
    for step in 1..=70 {
        let key = if step <= 62 {
            KeyCode::Down
        } else {
            KeyCode::Up
        };
        app.chat_widget.handle_key_event(KeyEvent::from(key));
        for (width, expected) in widths.into_iter().zip(initial) {
            let (step_height, rows) = render_in_terminal(&app.chat_widget, width, HEIGHT);
            let screen = rows.join("\n");
            assert_eq!(
                (step_height, title_row(&rows)),
                expected,
                "picker moved at width {width} after {step} key presses:\n{screen}"
            );
            saw_overflow |= screen.contains("›     • Agent 29") && screen.contains("+8 more jobs");
            if step == 29 && width == WIDTH {
                snapshot = Some(screen);
            }
        }
    }
    assert!(saw_overflow, "expected the long job list to be capped");
    insta::assert_snapshot!(
        "agent_picker_fixed_height_many_agents",
        snapshot.expect("snapshot captured")
    );
    assert_eq!(with_jobs.len(), 9);
    Ok(())
}

fn listed_subagent(
    thread_id: ThreadId,
    status: codex_app_server_protocol::ThreadStatus,
    spawn_edge_status: Option<codex_app_server_protocol::ThreadSpawnEdgeStatus>,
) -> codex_app_server_protocol::Thread {
    codex_app_server_protocol::Thread {
        attached_to_thread_id: None,
        originator: None,
        environments: None,
        id: thread_id.to_string(),
        extra: Some(codex_app_server_protocol::ThreadExtra { spawn_edge_status }),
        session_id: thread_id.to_string(),
        forked_from_id: None,
        parent_thread_id: None,
        preview: String::new(),
        ephemeral: false,
        section: None,
        section_entered_at: None,
        project_id: None,
        daybreak_enabled: None,
        daybreak_program_propagation_enrolled: None,
        history_mode: Default::default(),
        model_provider: "mock".to_string(),
        model: None,
        reasoning_effort: None,
        created_at: 1,
        updated_at: 1,
        recency_at: None,
        status,
        path: None,
        cwd: test_path_buf("/tmp/subagent").abs().into(),
        cli_version: "0.0.0".to_string(),
        source: codex_app_server_protocol::SessionSource::Unknown,
        can_accept_direct_input: None,
        thread_source: None,
        agent_nickname: None,
        agent_role: None,
        git_info: None,
        name: None,
        turns: Vec::new(),
    }
}

#[tokio::test]
async fn picker_lifecycle_follows_spawn_edges_not_load_state() -> Result<()> {
    use codex_app_server_protocol::ThreadSpawnEdgeStatus;
    use codex_app_server_protocol::ThreadStatus;
    let mut app = make_test_app().await;
    let app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let root = ThreadId::new();
    let unloaded_open = ThreadId::new();
    let closed = ThreadId::new();
    let legacy = ThreadId::new();
    app.bind_task_root(root);
    app.upsert_agent_picker_thread(
        root, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    // A stale unload marked this row closed; the open edge reopens it.
    app.upsert_agent_picker_thread(
        unloaded_open,
        /*agent_nickname*/ None,
        Some("worker".to_string()),
        /*is_closed*/ true,
    );

    let request_id = app.agents_mut().begin_picker_refresh(root).unwrap();
    app.apply_agent_picker_thread_refresh(
        &app_server,
        root,
        request_id,
        app.agents().status_revision_snapshot(),
        Ok(crate::app_event::AgentPickerThreadRefresh {
            threads: vec![
                listed_subagent(
                    unloaded_open,
                    ThreadStatus::NotLoaded,
                    Some(ThreadSpawnEdgeStatus::Open),
                ),
                listed_subagent(
                    closed,
                    ThreadStatus::NotLoaded,
                    Some(ThreadSpawnEdgeStatus::Closed),
                ),
                // Servers without lifecycle data keep the load-state fallback.
                listed_subagent(
                    legacy,
                    ThreadStatus::NotLoaded,
                    /*spawn_edge_status*/ None,
                ),
            ],
            archived_threads: std::collections::HashMap::new(),
        }),
    );

    let is_closed = |thread_id| app.agents().get(&thread_id).unwrap().is_closed;
    assert_eq!(
        (
            is_closed(unloaded_open),
            is_closed(closed),
            is_closed(legacy)
        ),
        (false, true, true)
    );
    assert_eq!(
        app.agents().subagent_counts(Some(root)).total,
        1,
        "the unloaded open child still counts as open"
    );

    // A local close after the request began outranks a stale "open".
    let request_id = app.agents_mut().begin_picker_refresh(root).unwrap();
    let revisions = app.agents().status_revision_snapshot();
    app.mark_agent_picker_thread_closed(unloaded_open);
    app.apply_agent_picker_thread_refresh(
        &app_server,
        root,
        request_id,
        revisions,
        Ok(crate::app_event::AgentPickerThreadRefresh {
            threads: vec![listed_subagent(
                unloaded_open,
                ThreadStatus::NotLoaded,
                Some(ThreadSpawnEdgeStatus::Open),
            )],
            archived_threads: std::collections::HashMap::new(),
        }),
    );
    assert!(app.agents().get(&unloaded_open).unwrap().is_closed);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn unloading_a_session_subagent_leaves_it_open_until_the_backend_says_closed() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let root = ThreadId::new();
    let child = ThreadId::new();
    app.bind_task_root(root);
    app.upsert_agent_picker_thread(
        child,
        /*agent_nickname*/ None,
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    app.agents_mut()
        .set_agent_path(child, Some("/root/worker".to_string()));
    app.ensure_thread_channel(child);

    app.enqueue_thread_notification(child, thread_closed_notification(child))
        .await?;

    assert!(!app.agents().get(&child).unwrap().is_closed);
    let mut refresh_requested = false;
    while let Ok(event) = app_event_rx.try_recv() {
        refresh_requested |= matches!(event, AppEvent::RefreshAgentPickerThreads);
    }
    assert!(refresh_requested);

    // Without lifecycle from the backend, the unload counts as a close, as before.
    let app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let request_id = app.agents_mut().begin_picker_refresh(root).unwrap();
    app.apply_agent_picker_thread_refresh(
        &app_server,
        root,
        request_id,
        app.agents().status_revision_snapshot(),
        Err("thread/list failed".to_string()),
    );
    assert!(app.agents().get(&child).unwrap().is_closed);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn picker_subagents_hotkeys_rebind_unbind_respect_search_and_render_footer() -> Result<()> {
    let (mut app, mut rx, _) = make_test_app_with_channels().await;
    let root = ThreadId::from_u128(/*value*/ 30);
    let running = ThreadId::from_u128(/*value*/ 31);
    let idle = ThreadId::from_u128(/*value*/ 32);
    let closed = ThreadId::from_u128(/*value*/ 33);
    app.bind_task_root(root);
    app.bind_thread_view(Some(running));
    for (id, name, is_closed) in [
        (root, None, false),
        (running, Some("Runner"), false),
        (idle, Some("Idle"), false),
        (closed, Some("Closed"), true),
    ] {
        app.upsert_agent_picker_thread(
            id,
            name.map(str::to_string),
            Some("worker".to_string()),
            is_closed,
        );
    }
    app.agents_mut().mark_running(running);

    // Default bindings: active child advertises wrap up + stop + close and dispatches without dismissing.
    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);
    insta::assert_snapshot!(
        "agent_picker_active_stop_normal_width",
        render_bottom_popup(&app.chat_widget, /*width*/ 96)
    );
    let narrow_active = render_bottom_popup(&app.chat_widget, /*width*/ 48);
    let narrow_normalized = narrow_active
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        narrow_normalized.contains(
            "enter select · / search · w wrap up · s stop · m compact · h shake · x close agent · c close idle · q hide inactive locally · esc back"
        ),
        "{narrow_active}"
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('w')));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::CooperativeStopAgentThread(id)) if id == running
    ));
    assert_eq!(
        app.chat_widget.active_view_id(),
        Some("agent-picker"),
        "cooperative wrap up keeps the picker open for live status updates"
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('s')));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::StopAgentThread(id)) if id == running
    ));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('m')));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::CompactAgentThread(id)) if id == running
    ));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('h')));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::ShakeAgentThread(id)) if id == running
    ));
    assert_eq!(
        app.chat_widget.active_view_id(),
        Some("agent-picker"),
        "stop, compact, and shake keep the picker open for live status updates"
    );

    // Slash search types configured action keys as query text without dispatching.
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('/')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('w')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('s')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('x')));
    assert!(rx.try_recv().is_err());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));

    // Main rejects all row actions; idle accepts compact/shake (not wrap-up/stop); closed rejects wrap-up/stop/compact/shake.
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Home)); // Main (idx 0)
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(/*value*/ 0)
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('w')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('s')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('m')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('h')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('x')));
    assert!(rx.try_recv().is_err());
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Down)); // Runner (idx 1)
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Down)); // Idle (idx 2)
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(/*value*/ 2)
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('w')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('s')));
    assert!(rx.try_recv().is_err());
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('m')));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::CompactAgentThread(id)) if id == idle
    ));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('h')));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::ShakeAgentThread(id)) if id == idle
    ));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Down)); // Closed (idx 3)
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(/*value*/ 3)
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('w')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('s')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('m')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('h')));
    assert!(rx.try_recv().is_err());

    // Custom rebinding updates both dispatch and footer hints together; old defaults stop firing.
    let custom_config: codex_config::types::TuiKeymap = toml::from_str(
        r#"
        [subagents]
        stop = "f6"
        stop_cooperative = "f7"
        close = "d"
        "#,
    )
    .expect("valid custom subagents keymap");
    let custom_keymap = crate::keymap::RuntimeKeymap::from_config(&custom_config)
        .expect("custom subagents keymap resolves");
    app.keymap = custom_keymap.clone();
    app.chat_widget
        .apply_keymap_update(custom_config, &custom_keymap);
    let params = app.agent_picker_selection_view_params(Some(/*value*/ 1));
    app.chat_widget.show_selection_view(params);
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(rendered.contains("f7 wrap up"), "{rendered}");
    assert!(rendered.contains("f6 stop"), "{rendered}");
    assert!(rendered.contains("d close agent"), "{rendered}");
    assert!(!rendered.contains("w wrap up"), "{rendered}");
    assert!(!rendered.contains("s stop"), "{rendered}");
    assert!(!rendered.contains("x close agent"), "{rendered}");

    // Old defaults no longer fire.
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('w')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('s')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('x')));
    assert!(rx.try_recv().is_err());

    // Custom keys type normally in slash search without dispatching.
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('/')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('d')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::F(6)));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::F(7)));
    assert!(rx.try_recv().is_err());
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(/*value*/ 2),
        "searching 'd' matched Idle before exiting search"
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Up));

    // Background refresh preserves selected row and custom hotkeys.
    assert!(app.update_agent_picker_rows_if_present());
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(/*value*/ 1)
    );

    // Custom wrap-up, stop, and close dispatch on the active child.
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::F(7)));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::CooperativeStopAgentThread(id)) if id == running
    ));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::F(6)));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::StopAgentThread(id)) if id == running
    ));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('d')));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::CloseAgentThread(id)) if id == running
    ));

    // Explicit unbinding omits all row-action hints and disables dispatch.
    let unbound_config: codex_config::types::TuiKeymap = toml::from_str(
        r#"
        [subagents]
        stop = []
        stop_cooperative = []
        compact = []
        shake = []
        close = []
        "#,
    )
    .expect("valid unbound subagents keymap");
    let unbound_keymap = crate::keymap::RuntimeKeymap::from_config(&unbound_config)
        .expect("unbound subagents keymap resolves");
    app.keymap = unbound_keymap.clone();
    app.chat_widget
        .apply_keymap_update(unbound_config, &unbound_keymap);
    let params = app.agent_picker_selection_view_params(Some(/*value*/ 1));
    app.chat_widget.show_selection_view(params);
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(!rendered.contains("wrap up"), "{rendered}");
    assert!(!rendered.contains("stop"), "{rendered}");
    assert!(!rendered.contains("compact"), "{rendered}");
    assert!(!rendered.contains("shake"), "{rendered}");
    assert!(!rendered.contains("close agent"), "{rendered}");
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('w')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('s')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('m')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('h')));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Char('x')));
    assert!(rx.try_recv().is_err());

    // Chord bindings in [tui.keymap.subagents] render chord hints and dispatch through KeyChordMatcher.
    let chord_config: codex_config::types::TuiKeymap = toml::from_str(
        r#"
        [subagents]
        stop = "ctrl-x s"
        "#,
    )
    .expect("valid chord subagents keymap");
    let chord_keymap = crate::keymap::RuntimeKeymap::from_config(&chord_config)
        .expect("chord subagents keymap resolves");
    app.keymap = chord_keymap.clone();
    app.chat_widget
        .apply_keymap_update(chord_config, &chord_keymap);
    let params = app.agent_picker_selection_view_params(Some(/*value*/ 1));
    app.chat_widget.show_selection_view(params);
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(rendered.contains("⌃x s stop"), "{rendered}");
    let mut matcher = crate::keymap::KeyChordMatcher::default();
    let contexts = app.chat_widget.keymap_contexts();
    assert!(contexts.contains(crate::keymap::KeymapContext::Subagents));
    assert!(matches!(
        matcher.advance(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &app.keymap.chords,
            contexts
        ),
        crate::keymap::KeyChordMatch::Pending(_)
    ));
    let crate::keymap::KeyChordMatch::Completed(dispatch) = matcher.advance(
        KeyEvent::from(KeyCode::Char('s')),
        &app.keymap.chords,
        contexts,
    ) else {
        panic!("expected completed subagents chord");
    };
    app.chat_widget.handle_key_event(dispatch);
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::StopAgentThread(id)) if id == running
    ));

    Ok(())
}
