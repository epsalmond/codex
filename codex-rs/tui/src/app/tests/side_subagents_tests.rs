//! Tests for side-conversation subagent ownership, `/subagents` scoping, switch-key behavior,
//! discard rules, and teardown isolation from main's subagents.

use super::*;
use crate::multi_agents::SubagentCounts;
use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::CollabAgentToolCallStatus;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::SessionSource as AppServerSessionSource;
use codex_app_server_protocol::SubAgentActivityKind;
use codex_app_server_protocol::ThreadStatus;
use codex_protocol::AgentPath;
use codex_protocol::protocol::SubAgentSource;
use pretty_assertions::assert_eq;

fn spawned_thread_started_notification(
    thread_id: ThreadId,
    parent_thread_id: ThreadId,
    depth: i32,
    agent_path: Option<&str>,
    nickname: Option<&str>,
    role: Option<&str>,
    ephemeral: bool,
) -> ServerNotification {
    ServerNotification::ThreadStarted(ThreadStartedNotification {
        thread: Thread {
            originator: None,
            environments: None,
            id: thread_id.to_string(),
            extra: None,
            session_id: thread_id.to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: Some(parent_thread_id.to_string()),
            preview: String::new(),
            ephemeral,
            section: None,
            section_entered_at: None,
            project_id: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            history_mode: Default::default(),
            model_provider: "openai".to_string(),
            model: None,
            reasoning_effort: None,
            created_at: 1,
            updated_at: 1,
            recency_at: Some(1),
            status: ThreadStatus::Idle,
            path: None,
            cwd: test_path_buf("/tmp/side-subagent").abs().into(),
            cli_version: "0.0.0".to_string(),
            source: AppServerSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                agent_path: agent_path
                    .map(|path| AgentPath::try_from(path).expect("valid agent path")),
                agent_nickname: nickname.map(ToOwned::to_owned),
                agent_role: role.map(ToOwned::to_owned),
            }),
            can_accept_direct_input: Some(true),
            thread_source: None,
            agent_nickname: nickname.map(ToOwned::to_owned),
            agent_role: role.map(ToOwned::to_owned),
            git_info: None,
            name: None,
            turns: Vec::new(),
        },
    })
}

fn subagent_activity_started_notification(
    sender_thread_id: ThreadId,
    child_thread_id: ThreadId,
    agent_path: &str,
) -> ServerNotification {
    ServerNotification::ItemCompleted(ItemCompletedNotification {
        content_token_count: None,
        thread_id: sender_thread_id.to_string(),
        turn_id: "turn-1".to_string(),
        completed_at_ms: 0,
        item: ThreadItem::untimed(ThreadItemPayload::SubAgentActivity {
            id: format!("activity-{child_thread_id}"),
            kind: SubAgentActivityKind::Started,
            agent_thread_id: child_thread_id.to_string(),
            agent_path: agent_path.to_string(),
            model: None,
            reasoning_effort: None,
        }),
    })
}

fn picker_selection_keys(app: &App) -> Vec<ThreadId> {
    app.agent_picker_selection_view_params(/*selected*/ None)
        .items
        .into_iter()
        .map(|item| {
            ThreadId::from_string(
                item.selection_key
                    .as_deref()
                    .expect("picker row should carry thread selection key"),
            )
            .expect("valid thread id")
        })
        .collect()
}

#[tokio::test]
async fn subagent_parent_ownership_tracked_from_thread_started_activity_and_collab_events()
-> Result<()> {
    let mut app = make_test_app().await;
    let main = ThreadId::from_u128(/*value*/ 10);
    let side = ThreadId::from_u128(/*value*/ 20);
    let main_child = ThreadId::from_u128(/*value*/ 11);
    let side_started_child = ThreadId::from_u128(/*value*/ 21);
    let side_grandchild = ThreadId::from_u128(/*value*/ 22);
    let side_activity_child = ThreadId::from_u128(/*value*/ 23);
    let side_collab_child = ThreadId::from_u128(/*value*/ 24);

    app.bind_task_root(main);
    app.bind_thread_view(Some(main));
    app.upsert_agent_picker_thread(main, None, None, /*is_closed*/ false);
    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    app.upsert_agent_picker_thread(side, None, None, /*is_closed*/ false);

    // Track from ThreadStarted (main child, side child, nested side grandchild).
    app.enqueue_thread_notification(
        main_child,
        spawned_thread_started_notification(
            main_child,
            main,
            /*depth*/ 1,
            Some("/root/main_worker"),
            Some("MainWorker"),
            Some("worker"),
            /*ephemeral*/ false,
        ),
    )
    .await?;
    app.enqueue_thread_notification(
        side_started_child,
        spawned_thread_started_notification(
            side_started_child,
            side,
            /*depth*/ 1,
            Some("/root/side_worker"),
            Some("SideWorker"),
            Some("explorer"),
            /*ephemeral*/ true,
        ),
    )
    .await?;
    app.enqueue_thread_notification(
        side_grandchild,
        spawned_thread_started_notification(
            side_grandchild,
            side_started_child,
            /*depth*/ 2,
            Some("/root/side_worker/nested"),
            Some("Nested"),
            Some("worker"),
            /*ephemeral*/ true,
        ),
    )
    .await?;

    // Track from SubAgentActivity emitted on the side thread.
    app.enqueue_thread_notification(
        side,
        subagent_activity_started_notification(side, side_activity_child, "/root/activity_child"),
    )
    .await?;

    // Track from CollabAgentToolCall(SpawnAgent) emitted on the side thread.
    app.enqueue_thread_notification(
        side,
        ServerNotification::ItemStarted(ItemStartedNotification {
            thread_id: side.to_string(),
            turn_id: "turn-2".to_string(),
            started_at_ms: 0,
            item: ThreadItem::untimed(ThreadItemPayload::CollabAgentToolCall {
                id: "spawn-1".to_string(),
                tool: CollabAgentTool::SpawnAgent,
                status: CollabAgentToolCallStatus::InProgress,
                sender_thread_id: side.to_string(),
                receiver_thread_ids: vec![side_collab_child.to_string()],
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: HashMap::new(),
            }),
        }),
    )
    .await?;

    assert_eq!(app.agents().parent_thread_id(main_child), Some(main));
    assert_eq!(
        app.agents().parent_thread_id(side_started_child),
        Some(side)
    );
    assert_eq!(
        app.agents().parent_thread_id(side_grandchild),
        Some(side_started_child)
    );
    assert_eq!(
        app.agents().parent_thread_id(side_activity_child),
        Some(side)
    );
    assert_eq!(app.agents().parent_thread_id(side_collab_child), Some(side));

    assert_eq!(app.owning_side_thread_id(main), None);
    assert_eq!(app.owning_side_thread_id(main_child), None);
    assert_eq!(app.owning_side_thread_id(side), Some(side));
    assert_eq!(app.owning_side_thread_id(side_started_child), Some(side));
    assert_eq!(app.owning_side_thread_id(side_grandchild), Some(side));
    assert_eq!(app.owning_side_thread_id(side_activity_child), Some(side));
    assert_eq!(app.owning_side_thread_id(side_collab_child), Some(side));

    assert_eq!(app.side_thread_for_subagent(side), None);
    assert_eq!(app.side_thread_for_subagent(side_grandchild), Some(side));

    // Deepest descendant comes first for safe teardown.
    let descendants = app.side_subagent_thread_ids(side);
    assert_eq!(descendants.first().copied(), Some(side_grandchild));
    assert_eq!(descendants.len(), 4);
    assert!(!descendants.contains(&main_child));
    Ok(())
}

#[tokio::test]
async fn subagents_picker_filters_to_current_conversation_in_main_side_and_nested_subagents()
-> Result<()> {
    let mut app = make_test_app().await;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let main = ThreadId::from_u128(/*value*/ 100);
    let main_child = ThreadId::from_u128(/*value*/ 101);
    let main_grandchild = ThreadId::from_u128(/*value*/ 102);
    let side_a = ThreadId::from_u128(/*value*/ 200);
    let side_a_child = ThreadId::from_u128(/*value*/ 201);
    let side_a_grandchild = ThreadId::from_u128(/*value*/ 202);
    let side_b = ThreadId::from_u128(/*value*/ 300);
    let side_b_child = ThreadId::from_u128(/*value*/ 301);

    app.bind_task_root(main);
    app.bind_thread_view(Some(main));
    app.chat_widget
        .set_feature_enabled(Feature::Collab, /*enabled*/ true);
    app.config.features.enable(Feature::Collab)?;

    app.upsert_agent_picker_thread(main, None, None, /*is_closed*/ false);
    for side in [side_a, side_b] {
        app.threads
            .side_threads
            .insert(side, SideThreadState::new(main));
        app.upsert_agent_picker_thread(side, None, None, /*is_closed*/ false);
        app.ensure_thread_channel(side);
    }

    // Both main and side subagents use `/root/...` agent paths (as in V2 multi-agent) and have
    // live local channels, verifying that neither path collisions nor `thread_event_channels`
    // cause side subagents to leak into main or another side conversation.
    for (child, parent, path, nickname, ephemeral) in [
        (main_child, main, "/root/worker", "MainWorker", false),
        (
            main_grandchild,
            main_child,
            "/root/worker/sub",
            "MainSub",
            false,
        ),
        (side_a_child, side_a, "/root/worker", "SideAWorker", true),
        (
            side_a_grandchild,
            side_a_child,
            "/root/worker/sub",
            "SideASub",
            true,
        ),
        (side_b_child, side_b, "/root/worker", "SideBWorker", true),
    ] {
        app.enqueue_thread_notification(
            child,
            spawned_thread_started_notification(
                child,
                parent,
                /*depth*/ 1,
                Some(path),
                Some(nickname),
                Some("worker"),
                ephemeral,
            ),
        )
        .await?;
    }

    // In main: only main and main's subagents appear.
    app.bind_thread_view(Some(main));
    app.open_agent_picker(&mut app_server).await;
    assert_eq!(
        picker_selection_keys(&app),
        vec![main, main_child, main_grandchild]
    );
    assert_eq!(
        app.agents().subagent_counts(Some(main)),
        SubagentCounts {
            waiting: 0,
            running: 0,
            total: 2,
        }
    );
    assert_eq!(
        app.adjacent_thread_id_with_backfill(&mut app_server, AgentNavigationDirection::Next)
            .await,
        Some(main_child)
    );

    // In main's subagent: still only main and main's subagents.
    app.bind_thread_view(Some(main_child));
    assert_eq!(
        picker_selection_keys(&app),
        vec![main, main_child, main_grandchild]
    );

    // In side_a: only side_a and side_a's subagents appear.
    app.bind_thread_view(Some(side_a));
    let side_a_params = app.agent_picker_selection_view_params(/*selected*/ None);
    assert_eq!(
        picker_selection_keys(&app),
        vec![side_a, side_a_child, side_a_grandchild]
    );
    assert_eq!(side_a_params.items[0].name, "Side");
    assert!(
        side_a_params.items[0].row_actions.is_empty(),
        "Side root row must not offer subagent stop/close shortcuts"
    );
    assert!(
        side_a_params.items[1]
            .row_actions
            .iter()
            .any(|action| action.id == "stop"),
        "side subagent row should expose the stop row action"
    );
    assert!(
        side_a_params.items[1]
            .row_actions
            .iter()
            .any(|action| action.id == "close" && action.action.is_some()),
        "side subagent row should expose an enabled close row action"
    );
    assert_eq!(
        app.agents().side_subagent_counts(side_a),
        SubagentCounts {
            waiting: 0,
            running: 0,
            total: 2,
        }
    );
    assert_eq!(
        app.adjacent_thread_id_with_backfill(&mut app_server, AgentNavigationDirection::Next)
            .await,
        Some(side_a_child)
    );

    // In side_a's direct child and nested grandchild: still only side_a's tree.
    for viewed in [side_a_child, side_a_grandchild] {
        app.bind_thread_view(Some(viewed));
        assert_eq!(
            picker_selection_keys(&app),
            vec![side_a, side_a_child, side_a_grandchild]
        );
    }
    assert_eq!(
        app.adjacent_thread_id_with_backfill(&mut app_server, AgentNavigationDirection::Next)
            .await,
        Some(side_a)
    );

    // In side_b: only side_b and side_b's subagent.
    app.bind_thread_view(Some(side_b));
    assert_eq!(picker_selection_keys(&app), vec![side_b, side_b_child]);

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn side_discard_rules_keep_side_alive_across_subagent_switches_and_discard_on_return_to_parent()
-> Result<()> {
    let mut app = make_test_app().await;
    let main = ThreadId::from_u128(/*value*/ 400);
    let main_child = ThreadId::from_u128(/*value*/ 401);
    let side = ThreadId::from_u128(/*value*/ 402);
    let side_child = ThreadId::from_u128(/*value*/ 403);
    let side_grandchild = ThreadId::from_u128(/*value*/ 404);

    app.bind_task_root(main);
    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    app.agents_mut().set_parent_thread(main_child, main);
    app.agents_mut().set_parent_thread(side_child, side);
    app.agents_mut()
        .set_parent_thread(side_grandchild, side_child);

    // From side: switching to side or any of its descendants keeps side alive.
    app.bind_thread_view(Some(side));
    assert_eq!(app.side_thread_to_discard_after_switch(side), None);
    assert_eq!(app.side_thread_to_discard_after_switch(side_child), None);
    assert_eq!(
        app.side_thread_to_discard_after_switch(side_grandchild),
        None
    );
    assert_eq!(app.side_thread_to_discard_after_switch(main), Some(side));
    assert!(app.side_start_block_message().is_some());

    // From side's subagent or grandchild: switching within the side tree keeps side alive;
    // returning to main discards side.
    for viewed in [side_child, side_grandchild] {
        app.bind_thread_view(Some(viewed));
        assert_eq!(app.side_thread_to_discard_after_switch(side), None);
        assert_eq!(app.side_thread_to_discard_after_switch(side_child), None);
        assert_eq!(
            app.side_thread_to_discard_after_switch(side_grandchild),
            None
        );
        assert_eq!(app.side_thread_to_discard_after_switch(main), Some(side));
        assert!(app.side_start_block_message().is_some());
    }

    // From main: never discards side.
    app.bind_thread_view(Some(main));
    assert_eq!(app.side_thread_to_discard_after_switch(side), None);
    assert_eq!(app.side_thread_to_discard_after_switch(side_child), None);
    assert_eq!(app.side_thread_to_discard_after_switch(main_child), None);
    assert_eq!(app.side_start_block_message(), None);
    Ok(())
}

#[tokio::test]
async fn toggle_side_conversation_returns_from_side_subagent_to_side_then_main() -> Result<()> {
    for scrollback_workspace in [false, true] {
        let mut app = make_test_app().await;
        if scrollback_workspace {
            app.config.features.enable(Feature::TuiWorkspace)?;
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut app_server =
            crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
        app.bind_test_backend(app_server.backend_id());

        let main_started = app_server.start_thread(&app.config).await?;
        let main = main_started.session.thread_id;
        app.enqueue_primary_thread_session(main_started.session, main_started.turns)
            .await?;

        let mut ephemeral_cfg = app.config.clone();
        ephemeral_cfg.ephemeral = true;
        let side_started = app_server.start_thread(&ephemeral_cfg).await?;
        let side = side_started.session.thread_id;
        app.threads
            .side_threads
            .insert(side, SideThreadState::new(main));
        app.ensure_thread_channel(side)
            .store
            .lock()
            .await
            .set_session(side_started.session, side_started.turns);
        app.upsert_agent_picker_thread(side, None, None, /*is_closed*/ false);

        let child_started = app_server.start_thread(&ephemeral_cfg).await?;
        let side_child = child_started.session.thread_id;
        app.ensure_thread_channel(side_child)
            .store
            .lock()
            .await
            .set_session(child_started.session, child_started.turns);
        app.upsert_agent_picker_thread(
            side_child,
            Some("Scout".to_string()),
            Some("explorer".to_string()),
            /*is_closed*/ false,
        );
        app.agents_mut().set_parent_thread(side_child, side);

        let grandchild_started = app_server.start_thread(&ephemeral_cfg).await?;
        let side_grandchild = grandchild_started.session.thread_id;
        app.ensure_thread_channel(side_grandchild)
            .store
            .lock()
            .await
            .set_session(grandchild_started.session, grandchild_started.turns);
        app.upsert_agent_picker_thread(
            side_grandchild,
            Some("Deep".to_string()),
            Some("worker".to_string()),
            /*is_closed*/ false,
        );
        app.agents_mut()
            .set_parent_thread(side_grandchild, side_child);

        // Select the side's nested subagent: side stays alive and toggle points back to side.
        app.select_agent_thread(&mut tui, &mut app_server, side_grandchild)
            .await?;
        assert_eq!(app.current_displayed_thread_id(), Some(side_grandchild));
        assert!(app.threads.side_threads.contains_key(&side));
        assert_eq!(app.side_conversation_target(side_grandchild), Some(side));

        // First switch key returns from the side's subagent to the side conversation.
        app.toggle_side_conversation(&mut tui, &mut app_server)
            .await?;
        assert_eq!(app.current_displayed_thread_id(), Some(side));
        assert!(app.threads.side_threads.contains_key(&side));

        // Second switch key returns from the side conversation to main.
        app.toggle_side_conversation(&mut tui, &mut app_server)
            .await?;
        assert_eq!(app.current_displayed_thread_id(), Some(main));
        assert!(app.threads.side_threads.contains_key(&side));

        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn discard_side_thread_closes_side_subagents_without_affecting_main_subagents() -> Result<()>
{
    let mut app = make_test_app().await;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    app.bind_test_backend(app_server.backend_id());

    let main = app_server
        .start_thread(&app.config)
        .await?
        .session
        .thread_id;
    app.bind_task_root(main);
    app.bind_thread_view(Some(main));
    app.upsert_agent_picker_thread(main, None, None, /*is_closed*/ false);

    let main_child = app_server
        .start_thread(&app.config)
        .await?
        .session
        .thread_id;
    app.ensure_thread_channel(main_child);
    app.upsert_agent_picker_thread(
        main_child,
        Some("MainChild".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    app.agents_mut().set_parent_thread(main_child, main);

    let mut ephemeral_cfg = app.config.clone();
    ephemeral_cfg.ephemeral = true;
    let side = app_server
        .start_thread(&ephemeral_cfg)
        .await?
        .session
        .thread_id;
    let side_child = app_server
        .start_thread(&ephemeral_cfg)
        .await?
        .session
        .thread_id;
    let side_grandchild = app_server
        .start_thread(&ephemeral_cfg)
        .await?
        .session
        .thread_id;

    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    for id in [side, side_child, side_grandchild] {
        app.ensure_thread_channel(id);
        app.upsert_agent_picker_thread(id, None, None, /*is_closed*/ false);
    }
    app.agents_mut().set_parent_thread(side_child, side);
    app.agents_mut()
        .set_parent_thread(side_grandchild, side_child);

    assert!(app.discard_side_thread(&mut app_server, side).await);

    for closed in [side, side_child, side_grandchild] {
        assert!(!app.threads.side_threads.contains_key(&closed));
        assert_eq!(app.agents().get(&closed), None);
        assert!(!app.threads.thread_event_channels.contains_key(&closed));
        assert!(app.threads.abandoned_side_threads.contains(&closed));
    }
    assert!(app.agents().get(&main_child).is_some());
    assert!(app.threads.thread_event_channels.contains_key(&main_child));
    assert!(!app.threads.abandoned_side_threads.contains(&main_child));
    assert_eq!(picker_selection_keys(&app), vec![main, main_child]);

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn discard_side_thread_in_background_closes_side_subagents_and_ignores_late_events()
-> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    app.bind_test_backend(app_server.backend_id());

    let main = ThreadId::from_u128(/*value*/ 500);
    let main_child = ThreadId::from_u128(/*value*/ 501);
    let side = ThreadId::from_u128(/*value*/ 502);
    let side_child = ThreadId::from_u128(/*value*/ 503);
    let side_grandchild = ThreadId::from_u128(/*value*/ 504);

    app.bind_task_root(main);
    app.bind_thread_view(Some(main));
    app.upsert_agent_picker_thread(main, None, None, /*is_closed*/ false);
    app.ensure_thread_channel(main_child);
    app.upsert_agent_picker_thread(main_child, None, None, /*is_closed*/ false);
    app.agents_mut().set_parent_thread(main_child, main);

    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    for id in [side, side_child, side_grandchild] {
        app.ensure_thread_channel(id);
        app.upsert_agent_picker_thread(id, None, None, /*is_closed*/ false);
    }
    app.agents_mut().set_parent_thread(side_child, side);
    app.agents_mut()
        .set_parent_thread(side_grandchild, side_child);

    app.discard_side_thread_in_background(&mut app_server, side)
        .await;

    for closed in [side, side_child, side_grandchild] {
        assert!(!app.threads.side_threads.contains_key(&closed));
        assert_eq!(app.agents().get(&closed), None);
        assert!(!app.threads.thread_event_channels.contains_key(&closed));
        assert!(app.threads.abandoned_side_threads.contains(&closed));
    }
    assert!(app.agents().get(&main_child).is_some());
    assert!(app.threads.thread_event_channels.contains_key(&main_child));

    // Late notifications and approval requests for closed side subagents are ignored.
    for closed in [side_child, side_grandchild] {
        app.enqueue_thread_notification(
            closed,
            agent_message_delta_notification(closed, "turn-1", "item-1", "late"),
        )
        .await?;
        assert!(!app.threads.thread_event_channels.contains_key(&closed));

        app.handle_app_server_event(
            &app_server,
            codex_app_server_client::AppServerEvent::ServerRequest(Box::new(
                exec_approval_request(closed, "turn-1", "item-1", Some("approval-late")),
            )),
        )
        .await;
        let resolution = app
            .threads
            .pending_app_server_requests
            .take_resolution(
                &closed.to_string(),
                Op::ExecApproval {
                    id: "approval-late".to_string(),
                    turn_id: None,
                    decision: codex_app_server_protocol::CommandExecutionApprovalDecision::Accept,
                },
            )
            .expect("approval resolution should serialize");
        assert_eq!(resolution, None);
    }

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn discard_closed_side_thread_cleans_up_subagents_so_they_never_leak_into_main() {
    let mut app = make_test_app().await;
    let main = ThreadId::from_u128(/*value*/ 600);
    let side = ThreadId::from_u128(/*value*/ 601);
    let side_child = ThreadId::from_u128(/*value*/ 602);
    let side_grandchild = ThreadId::from_u128(/*value*/ 603);

    app.bind_task_root(main);
    app.bind_thread_view(Some(main));
    app.upsert_agent_picker_thread(main, None, None, /*is_closed*/ false);
    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    for id in [side, side_child, side_grandchild] {
        app.upsert_agent_picker_thread(id, None, None, /*is_closed*/ false);
    }
    app.agents_mut().set_parent_thread(side_child, side);
    app.agents_mut()
        .set_parent_thread(side_grandchild, side_child);

    app.discard_closed_side_thread(side).await;

    assert_eq!(app.agents().get(&side), None);
    assert_eq!(app.agents().get(&side_child), None);
    assert_eq!(app.agents().get(&side_grandchild), None);
    assert_eq!(picker_selection_keys(&app), vec![main]);
}

#[tokio::test]
async fn sidebar_close_warns_about_open_side_subagents_before_closing() {
    let mut app = make_test_app().await;
    let main = ThreadId::from_u128(/*value*/ 700);
    let side = ThreadId::from_u128(/*value*/ 701);
    let side_child = ThreadId::from_u128(/*value*/ 702);

    app.bind_task_root(main);
    app.bind_thread_view(Some(side));
    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    app.upsert_agent_picker_thread(side, None, None, /*is_closed*/ false);
    app.upsert_agent_picker_thread(side_child, None, None, /*is_closed*/ false);
    app.agents_mut().set_parent_thread(side_child, side);

    sidebar_close::confirm_archive(&mut app, side).await;

    let dialog = app
        .chat_widget
        .centered_dialog()
        .expect("archive confirmation dialog");
    let area = Rect::new(
        /*x*/ 0,
        /*y*/ 0,
        /*width*/ 80,
        dialog.desired_height(/*width*/ 80),
    );
    let mut buffer = Buffer::empty(area);
    dialog.render(area, &mut buffer);
    let text = buffer_text(&buffer);
    assert!(
        text.contains("close its subagent"),
        "expected warning about closing side subagent, got:\n{text}"
    );
}

async fn start_mock_rpc_server(
    fail_unsubscribe_ids: HashSet<ThreadId>,
) -> Result<(
    AppServerSession,
    tokio::task::JoinHandle<Result<Vec<(String, Option<String>)>>>,
)> {
    use codex_app_server_protocol::JSONRPCMessage;
    use futures::SinkExt;
    use futures::StreamExt;
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let mut recorded = Vec::new();
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let JSONRPCMessage::Request(request) = serde_json::from_str(&text)? else {
                continue;
            };
            let thread_id = request
                .params
                .as_ref()
                .and_then(|params| params.get("threadId"))
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned);
            if request.method != "initialize" {
                recorded.push((request.method.clone(), thread_id.clone()));
            }
            let mut reply = match request.method.as_str() {
                "initialize" => json!({"result": {"userAgent": "side-subagents-test/1.0"}}),
                "turn/interrupt" => json!({"result": {}}),
                "thread/unsubscribe" => {
                    let should_fail = thread_id
                        .as_deref()
                        .and_then(|id| ThreadId::from_string(id).ok())
                        .is_some_and(|id| fail_unsubscribe_ids.contains(&id));
                    if should_fail {
                        json!({"error": {"code": -32603, "message": "simulated unsubscribe failure"}})
                    } else {
                        json!({"result": {"status": "unsubscribed"}})
                    }
                }
                "thread/archive" | "thread/agent/close" => json!({"result": {}}),
                "thread/read" => json!({
                    "error": {"code": -32603, "message": "simulated thread/read failure"}
                }),
                "thread/list" => json!({"result": {"data": [], "nextCursor": null}}),
                "thread/pendingCompletions/list" => {
                    json!({"result": {"data": [], "nextCursor": null}})
                }
                "thread/turns/list" => {
                    json!({"result": {"data": [], "nextCursor": null, "backwardsCursor": null}})
                }
                method => panic!("unexpected RPC method in mock server: {method}"),
            };
            reply["id"] = json!(request.id);
            socket.send(Message::Text(reply.to_string().into())).await?;
        }
        Ok::<_, color_eyre::Report>(recorded)
    });
    let client = crate::connect_remote_app_server(crate::RemoteAppServerEndpoint::WebSocket {
        websocket_url,
        auth_token: None,
    })
    .await?;
    let app_server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        client,
        crate::app_server_session::ThreadParamsMode::Remote,
    );
    Ok((app_server, server))
}

#[tokio::test]
async fn discard_side_thread_partial_subagent_failure_preserves_ancestry_and_keeps_side()
-> Result<()> {
    let mut app = make_test_app().await;
    let main = ThreadId::from_u128(/*value*/ 800);
    let side = ThreadId::from_u128(/*value*/ 801);
    let side_child = ThreadId::from_u128(/*value*/ 802);
    let side_grandchild = ThreadId::from_u128(/*value*/ 803);
    let side_sibling = ThreadId::from_u128(/*value*/ 804);

    let (mut app_server, server) = start_mock_rpc_server(HashSet::from([side_grandchild])).await?;
    app.bind_test_backend(app_server.backend_id());
    app.bind_task_root(main);
    app.bind_thread_view(Some(main));
    app.upsert_agent_picker_thread(main, None, None, /*is_closed*/ false);

    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    for id in [side, side_child, side_grandchild, side_sibling] {
        app.ensure_thread_channel(id);
        app.upsert_agent_picker_thread(id, None, None, /*is_closed*/ false);
    }
    app.agents_mut().set_parent_thread(side_child, side);
    app.agents_mut()
        .set_parent_thread(side_grandchild, side_child);
    app.agents_mut().set_parent_thread(side_sibling, side);

    assert!(!app.discard_side_thread(&mut app_server, side).await);

    // Ancestors of the failed grandchild (`side_child` and `side`) stay intact so the grandchild
    // remains owned by `side` and never leaks into main's `/subagents`, while the unrelated
    // sibling branch could still close cleanly.
    assert!(app.threads.side_threads.contains_key(&side));
    assert!(app.agents().get(&side_child).is_some());
    assert!(app.agents().get(&side_grandchild).is_some());
    assert_eq!(app.owning_side_thread_id(side_grandchild), Some(side));
    assert_eq!(app.agents().get(&side_sibling), None);
    assert_eq!(picker_selection_keys(&app), vec![main]);

    app_server.shutdown().await?;
    let recorded = server.await??;
    assert!(
        !recorded.iter().any(|(method, id)| {
            method == "thread/unsubscribe"
                && (id.as_deref() == Some(&side_child.to_string())
                    || id.as_deref() == Some(&side.to_string()))
        }),
        "ancestors of failed grandchild must not be unsubscribed: {recorded:?}"
    );
    Ok(())
}

#[tokio::test]
async fn close_agent_picker_thread_and_close_idle_skip_archive_for_temporary_side_subagents()
-> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let main = ThreadId::from_u128(/*value*/ 900);
    let main_child = ThreadId::from_u128(/*value*/ 901);
    let side = ThreadId::from_u128(/*value*/ 902);
    let side_child = ThreadId::from_u128(/*value*/ 903);
    let side_grandchild = ThreadId::from_u128(/*value*/ 904);
    let side_idle = ThreadId::from_u128(/*value*/ 905);
    let side_partial_parent = ThreadId::from_u128(/*value*/ 906);
    let side_partial_grandchild = ThreadId::from_u128(/*value*/ 907);

    let (mut app_server, server) =
        start_mock_rpc_server(HashSet::from([side_partial_parent])).await?;
    app.bind_test_backend(app_server.backend_id());
    app.bind_task_root(main);
    app.bind_thread_view(Some(main));
    app.upsert_agent_picker_thread(main, None, None, /*is_closed*/ false);
    app.upsert_agent_picker_thread(main_child, None, None, /*is_closed*/ false);
    app.agents_mut().set_parent_thread(main_child, main);
    app.agents_mut().set_pending_jobs(main_child, Some(vec![]));

    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    for id in [
        side,
        side_child,
        side_grandchild,
        side_idle,
        side_partial_parent,
        side_partial_grandchild,
    ] {
        app.upsert_agent_picker_thread(id, None, None, /*is_closed*/ false);
    }
    app.agents_mut().set_parent_thread(side_child, side);
    app.agents_mut()
        .set_parent_thread(side_grandchild, side_child);
    app.agents_mut().set_parent_thread(side_idle, side);
    app.agents_mut()
        .set_parent_thread(side_partial_parent, side);
    app.agents_mut()
        .set_parent_thread(side_partial_grandchild, side_partial_parent);
    for id in [side_child, side_grandchild, side_idle] {
        app.agents_mut().set_pending_jobs(id, Some(vec![]));
    }
    // Keep partial-failure subtree busy so `close_idle_agent_picker_threads` only targets
    // `side_idle`.
    app.agents_mut().mark_running(side_partial_parent);

    // Per-row close of a temporary side subagent interrupts + unsubscribes its subtree without
    // calling `thread/archive`, while keeping the side conversation active and alive.
    app.bind_thread_view(Some(side));
    app.close_agent_picker_thread(&mut tui, &mut app_server, side_child)
        .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(side));
    assert!(app.threads.side_threads.contains_key(&side));
    assert!(app.agents().get(&side_child).unwrap().is_closed);
    assert!(app.agents().get(&side_grandchild).unwrap().is_closed);

    // Close-all-idle in a temporary side conversation interrupts + unsubscribes `side_idle`
    // without calling `thread/archive` and without touching `main_child`.
    app.close_idle_agent_picker_threads(&mut tui, &mut app_server)
        .await?;
    assert!(app.agents().get(&side_idle).unwrap().is_closed);
    assert!(!app.agents().get(&main_child).unwrap().is_closed);

    // Partial failure in `close_agent_picker_thread`: `side_partial_grandchild` unsubscribes
    // before `side_partial_parent` fails, so the grandchild is still marked closed locally.
    app.close_agent_picker_thread(&mut tui, &mut app_server, side_partial_parent)
        .await?;
    assert!(
        app.agents()
            .get(&side_partial_grandchild)
            .unwrap()
            .is_closed
    );
    assert!(!app.agents().get(&side_partial_parent).unwrap().is_closed);

    // Main subagents close through the owner-checked `thread/agent/close` RPC.
    app.bind_thread_view(Some(main));
    app.close_agent_picker_thread(&mut tui, &mut app_server, main_child)
        .await?;
    assert!(app.agents().get(&main_child).unwrap().is_closed);

    app_server.shutdown().await?;
    let recorded = server.await??;

    let closed_via_agent_close: Vec<&str> = recorded
        .iter()
        .filter(|(method, _)| method == "thread/agent/close")
        .filter_map(|(_, id)| id.as_deref())
        .collect();
    assert_eq!(
        closed_via_agent_close,
        vec![main_child.to_string().as_str()]
    );
    assert!(
        recorded
            .iter()
            .all(|(method, _)| method != "thread/archive"),
        "picker close should use thread/agent/close rather than thread/archive: {recorded:?}"
    );

    let unsubscribed_ids: Vec<&str> = recorded
        .iter()
        .filter(|(method, _)| method == "thread/unsubscribe")
        .filter_map(|(_, id)| id.as_deref())
        .collect();
    assert_eq!(
        unsubscribed_ids,
        vec![
            side_grandchild.to_string().as_str(),
            side_child.to_string().as_str(),
            side_idle.to_string().as_str(),
            side_partial_grandchild.to_string().as_str(),
            side_partial_parent.to_string().as_str(),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn late_thread_started_from_abandoned_side_thread_is_rejected_by_ownership_routing()
-> Result<()> {
    let mut app = make_test_app().await;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    app.bind_test_backend(app_server.backend_id());

    let main = ThreadId::from_u128(/*value*/ 950);
    let side = ThreadId::from_u128(/*value*/ 951);
    let late_child = ThreadId::from_u128(/*value*/ 952);

    app.bind_task_root(main);
    app.bind_thread_view(Some(main));
    app.upsert_agent_picker_thread(main, None, None, /*is_closed*/ false);
    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    app.ensure_thread_channel(side);
    app.upsert_agent_picker_thread(side, None, None, /*is_closed*/ false);

    app.discard_side_thread_in_background(&mut app_server, side)
        .await;

    let late_started = spawned_thread_started_notification(
        late_child,
        side,
        /*depth*/ 1,
        Some("/root/late_child"),
        Some("LateChild"),
        Some("worker"),
        /*ephemeral*/ true,
    );

    assert!(!app.owns_thread_for_routing(side));
    assert!(
        !app.owns_untracked_notification(&app_server, late_child, &late_started)
            .await
    );

    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(late_started)),
    )
    .await;

    assert_eq!(app.agents().get(&late_child), None);
    assert!(!app.threads.thread_event_channels.contains_key(&late_child));
    assert_eq!(picker_selection_keys(&app), vec![main]);

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stop_agent_picker_thread_scopes_to_side_conversation_and_skips_main_refresh() -> Result<()>
{
    let mut app = make_test_app().await;
    let main = ThreadId::from_u128(/*value*/ 960);
    let main_child = ThreadId::from_u128(/*value*/ 961);
    let side = ThreadId::from_u128(/*value*/ 962);
    let side_child = ThreadId::from_u128(/*value*/ 963);
    let stale_side_child = ThreadId::from_u128(/*value*/ 964);

    let (mut app_server, server) = start_mock_rpc_server(HashSet::new()).await?;
    app.bind_test_backend(app_server.backend_id());
    app.bind_task_root(main);
    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    app.bind_thread_view(Some(side));

    for (id, name) in [
        (main, None),
        (main_child, Some("MainChild")),
        (side, None),
        (side_child, Some("SideChild")),
        (stale_side_child, Some("StaleSideChild")),
    ] {
        app.upsert_agent_picker_thread(
            id,
            name.map(str::to_string),
            None,
            /*is_closed*/ false,
        );
    }
    app.agents_mut().set_parent_thread(main_child, main);
    app.agents_mut().set_parent_thread(side_child, side);
    app.agents_mut().set_parent_thread(stale_side_child, side);

    for (id, turn_id) in [
        (main_child, "turn-main-child"),
        (side, "turn-side-root"),
        (side_child, "turn-side-child"),
    ] {
        app.ensure_thread_channel(id);
        app.enqueue_thread_notification(id, turn_started_notification(id, turn_id))
            .await?;
    }
    app.agents_mut().mark_running(stale_side_child);

    // Refuses the Side root and out-of-scope main subagent.
    app.stop_agent_picker_thread(&mut app_server, side).await;
    app.stop_agent_picker_thread(&mut app_server, main_child)
        .await;

    // Stops the active side subagent.
    app.stop_agent_picker_thread(&mut app_server, side_child)
        .await;

    // Stale/error path inside a side conversation must not refresh main's DB via `thread/list`.
    app.stop_agent_picker_thread(&mut app_server, stale_side_child)
        .await;

    app_server.shutdown().await?;
    let recorded = server.await??;

    let interrupted: Vec<&str> = recorded
        .iter()
        .filter(|(method, _)| method == "turn/interrupt")
        .filter_map(|(_, id)| id.as_deref())
        .collect();
    assert_eq!(interrupted, vec![side_child.to_string().as_str()]);
    assert!(
        recorded.iter().any(|(method, id)| method == "thread/read"
            && id.as_deref() == Some(stale_side_child.to_string().as_str())),
        "stale side child should attempt thread/read fallback: {recorded:?}"
    );
    assert!(
        !recorded.iter().any(|(method, _)| method == "thread/list"),
        "stopping a side subagent must not trigger main DB thread/list refresh: {recorded:?}"
    );
    Ok(())
}
