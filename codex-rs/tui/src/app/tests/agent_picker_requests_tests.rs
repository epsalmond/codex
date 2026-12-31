use super::session_lifecycle_requests::recorded_params;
use super::session_lifecycle_requests::start_recording_app_server;
use super::*;
use crate::app::session_lifecycle::FreshSessionStart;
use app_test_support::create_fake_parented_rollout_with_source;
use codex_state::SqliteConfig;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn visible_picker_retries_an_empty_preview_after_a_new_completion() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.start_fresh_session(
        &mut tui,
        &mut app_server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    let root_thread_id = app.chat_widget.thread_id().expect("root thread started");
    app.start_fresh_session(
        &mut tui,
        &mut app_server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    let child_thread_id = app.chat_widget.thread_id().expect("child thread started");
    app.bind_task_root(root_thread_id);
    app.upsert_agent_picker_thread(
        child_thread_id,
        Some("worker".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );
    app.agents_mut()
        .start_picker_preview_generation(root_thread_id);
    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);

    app.refresh_agent_picker_previews(&app_server, root_thread_id, vec![child_thread_id]);
    let first_preview_event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = app_event_rx.recv().await.expect("app event channel");
            if matches!(&event, AppEvent::AgentPickerPreviewsLoaded { .. }) {
                break Ok::<_, color_eyre::eyre::Report>(event);
            }
            Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
        }
    })
    .await??;
    Box::pin(app.handle_event(&mut tui, &mut app_server, first_preview_event)).await?;
    assert!(
        app.agents()
            .picker_details(&child_thread_id)
            .is_none_or(|details| details.response_preview.is_none())
    );

    app.refresh_agent_picker_previews(&app_server, root_thread_id, vec![child_thread_id]);
    assert_eq!(
        recorded_params(&requests, "thread/turns/list")
            .iter()
            .filter(|params| params["threadId"] == child_thread_id.to_string())
            .count(),
        1,
        "discovery in the same open must not retry an empty or failed history read"
    );

    app.enqueue_thread_notification(
        child_thread_id,
        turn_completed_notification(child_thread_id, "later-turn", TurnStatus::Completed),
    )
    .await?;
    let fallback_event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = app_event_rx.recv().await.expect("app event channel");
            if matches!(&event, AppEvent::AgentPickerPreviewNeeded(_)) {
                break Ok::<_, color_eyre::eyre::Report>(event);
            }
            Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
        }
    })
    .await??;
    Box::pin(app.handle_event(&mut tui, &mut app_server, fallback_event)).await?;
    let second_preview_event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = app_event_rx.recv().await.expect("app event channel");
            if matches!(&event, AppEvent::AgentPickerPreviewsLoaded { .. }) {
                break Ok::<_, color_eyre::eyre::Report>(event);
            }
            Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
        }
    })
    .await??;
    Box::pin(app.handle_event(&mut tui, &mut app_server, second_preview_event)).await?;

    assert_eq!(
        recorded_params(&requests, "thread/turns/list")
            .iter()
            .filter(|params| params["threadId"] == child_thread_id.to_string())
            .count(),
        2,
        "a distinct visible completion permits one fallback history read"
    );
    assert!(
        recorded_params(&requests, "thread/turns/list")
            .iter()
            .filter(|params| params["threadId"] == child_thread_id.to_string())
            .all(|params| {
                params["limit"] == 20
                    && params["sortDirection"] == "desc"
                    && params["itemsView"] == "full"
            })
    );
    assert!(
        recorded_params(&requests, "thread/resume").is_empty(),
        "preview backfill must not resume an agent"
    );
    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn overlapping_preview_backfills_share_the_sixteen_request_limit() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let root = ThreadId::new();
    let children = (0..17).map(|_| ThreadId::new()).collect::<Vec<_>>();
    app.bind_task_root(root);
    for child in &children {
        app.upsert_agent_picker_thread(
            *child,
            /*agent_nickname*/ None,
            Some("worker".to_string()),
            /*is_closed*/ false,
        );
    }
    app.agents_mut().start_picker_preview_generation(root);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let (observed_tx, mut observed_rx) = mpsc::unbounded_channel();
    let release_gate = Arc::new(Semaphore::new(/*permits*/ 0));
    let active = Arc::new(AtomicUsize::new(/*v*/ 0));
    let max_active = Arc::new(AtomicUsize::new(/*v*/ 0));
    let server_gate = Arc::clone(&release_gate);
    let server_active = Arc::clone(&active);
    let server_max_active = Arc::clone(&max_active);
    let proxy = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let websocket = accept_async(stream).await?;
        let (mut sink, mut source) = websocket.split();
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(message) = write_rx.recv().await {
                sink.send(message).await?;
            }
            Ok::<_, color_eyre::Report>(())
        });
        while let Some(frame) = source.next().await {
            let text = match frame? {
                Message::Text(text) => text,
                Message::Close(_) => break,
                _ => continue,
            };
            let request: serde_json::Value = serde_json::from_str(&text)?;
            let Some(method) = request["method"].as_str() else {
                continue;
            };
            if method == "initialize" {
                let response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": {
                        "userAgent": "codex-tui-test",
                        "codexHome": "/tmp/codex-tui-test"
                    }
                });
                write_tx
                    .send(Message::Text(response.to_string().into()))
                    .expect("test WebSocket writer remains open");
            } else if method == "thread/turns/list" {
                let current = server_active.fetch_add(/*val*/ 1, Ordering::SeqCst) + 1;
                server_max_active.fetch_max(current, Ordering::SeqCst);
                let thread_id = request["params"]["threadId"]
                    .as_str()
                    .expect("history request has a thread id")
                    .to_string();
                observed_tx
                    .send(thread_id)
                    .expect("test receiver remains open");
                let request_id = request["id"].clone();
                let response_tx = write_tx.clone();
                let response_gate = Arc::clone(&server_gate);
                let response_active = Arc::clone(&server_active);
                tokio::spawn(async move {
                    response_gate
                        .acquire()
                        .await
                        .expect("gate remains open")
                        .forget();
                    response_active.fetch_sub(/*val*/ 1, Ordering::SeqCst);
                    let response = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "result": {
                            "data": [],
                            "nextCursor": null,
                            "backwardsCursor": null
                        }
                    });
                    response_tx
                        .send(Message::Text(response.to_string().into()))
                        .expect("test WebSocket writer remains open");
                });
            }
        }
        drop(write_tx);
        writer.await??;
        Ok::<_, color_eyre::Report>(())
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

    app.refresh_agent_picker_previews(&app_server, root, children[..10].to_vec());
    app.refresh_agent_picker_previews(&app_server, root, children[10..].to_vec());

    for _ in 0..16 {
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), observed_rx.recv())
            .await?
            .expect("history request observed");
    }
    assert_eq!(max_active.load(Ordering::SeqCst), 16);
    assert!(
        tokio::time::timeout(Duration::from_millis(/*millis*/ 100), observed_rx.recv())
            .await
            .is_err()
    );

    release_gate.add_permits(/*n*/ 1);
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), observed_rx.recv())
        .await?
        .expect("seventeenth request starts when one permit is released");
    assert_eq!(max_active.load(Ordering::SeqCst), 16);
    release_gate.add_permits(/*n*/ 16);

    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            loop {
                if matches!(
                    app_event_rx.recv().await,
                    Some(AppEvent::AgentPickerPreviewsLoaded { .. })
                ) {
                    break;
                }
            }
        })
        .await?;
    }
    app_server.shutdown().await?;
    proxy.await??;
    assert_eq!(active.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn close_idle_archives_only_idle_subtrees() -> Result<()> {
    let (mut app, mut rx, _) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.start_fresh_session(
        &mut tui,
        &mut app_server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    let root = app.chat_widget.thread_id().unwrap();
    let mut children = Vec::new();
    for (index, name) in ["idle", "busy"].into_iter().enumerate() {
        let child = ThreadId::from_string(
            &create_fake_parented_rollout_with_source(
                &app.config.codex_home,
                &format!("2026-10-03T02-00-0{index}"),
                &format!("2026-10-03T02:00:0{index}Z"),
                name,
                Some(&app.config.model_provider_id),
                /*git_info*/ None,
                RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id: root,
                    depth: 1,
                    agent_path: None,
                    agent_nickname: Some(name.into()),
                    agent_role: None,
                }),
                root.into(),
                root,
            )
            .expect("child rollout"),
        )?;
        app_server
            .resume_thread(
                &app.local_settings,
                app.config.clone(),
                child,
                app.resume_model_settings(&app.config),
            )
            .await?;
        app.upsert_agent_picker_thread(
            child,
            Some(name.into()),
            /*agent_role*/ None,
            /*is_closed*/ false,
        );
        app.agents_mut()
            .set_agent_path(child, Some(format!("/root/{name}")));
        children.push(child);
    }
    let (idle, busy) = (children[0], children[1]);
    app.bind_task_root(root);
    app.agents_mut().set_pending_jobs(idle, Some(Vec::new()));
    app.agents_mut().mark_running(busy);
    while rx.try_recv().is_ok() {}

    app.close_idle_agent_picker_threads(&mut tui, &mut app_server)
        .await?;

    assert_eq!(
        recorded_params(&requests, "thread/agent/close"),
        vec![serde_json::json!({ "threadId": idle.to_string() })]
    );
    assert!(recorded_params(&requests, "thread/archive").is_empty());
    assert!(app.agents().get(&idle).unwrap().is_closed);
    assert!(!app.agents().get(&busy).unwrap().is_closed);
    assert!(next_history_message(&mut rx).contains("Closed 1 idle subagent."));
    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn close_agent_archives_child_returns_main_and_preserves_failures() -> Result<()> {
    let (mut app, mut rx, _) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.start_fresh_session(
        &mut tui,
        &mut app_server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    let root = app.chat_widget.thread_id().unwrap();
    // A missing backend thread must leave the cached row available after failure.
    let missing = ThreadId::new();
    app.upsert_agent_picker_thread(
        missing,
        Some("missing".into()),
        /*agent_role*/ None,
        /*is_closed*/ false,
    );
    while rx.try_recv().is_ok() {}
    app.close_agent_picker_thread(&mut tui, &mut app_server, missing)
        .await?;
    assert!(
        app.agents()
            .visible_threads()
            .iter()
            .any(|(id, _)| *id == missing)
    );
    assert!(next_history_message(&mut rx).contains("Failed to close agent"));
    // Use a saved rollout so archive exercises the public app-server request.
    let child = ThreadId::from_string(
        &create_fake_parented_rollout_with_source(
            &app.config.codex_home,
            "2026-10-03T01-00-00",
            "2026-10-03T01:00:00Z",
            "archive child",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
            RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root,
                depth: 1,
                agent_path: None,
                agent_nickname: Some("child".into()),
                agent_role: None,
            }),
            root.into(),
            root,
        )
        .expect("child rollout"),
    )?;
    let grandchild = ThreadId::from_string(
        &create_fake_parented_rollout_with_source(
            &app.config.codex_home,
            "2026-10-03T01-00-01",
            "2026-10-03T01:00:01Z",
            "archive grandchild",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
            RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child,
                depth: 2,
                agent_path: None,
                agent_nickname: Some("grandchild".into()),
                agent_role: None,
            }),
            root.into(),
            child,
        )
        .expect("grandchild rollout"),
    )?;
    app.bind_task_root(root);
    app.upsert_agent_picker_thread(
        root, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    app.upsert_agent_picker_thread(
        child,
        Some("child".into()),
        /*agent_role*/ None,
        /*is_closed*/ false,
    );
    let sibling = ThreadId::from_string(
        &create_fake_parented_rollout_with_source(
            &app.config.codex_home,
            "2026-10-03T01-00-02",
            "2026-10-03T01:00:02Z",
            "archive sibling",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
            RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root,
                depth: 1,
                agent_path: None,
                agent_nickname: Some("sibling".into()),
                agent_role: None,
            }),
            root.into(),
            root,
        )
        .expect("sibling rollout"),
    )?;
    // Load saved fixtures before navigation, as real spawned children are loaded.
    for id in [child, grandchild, sibling] {
        app_server
            .resume_thread(
                &app.local_settings,
                app.config.clone(),
                id,
                app.resume_model_settings(&app.config),
            )
            .await?;
    }
    app.select_agent_thread(&mut tui, &mut app_server, child)
        .await?;
    app.select_agent_thread(&mut tui, &mut app_server, grandchild)
        .await?;
    assert_eq!(app.active_thread_id(), Some(grandchild));
    app.upsert_agent_picker_thread(
        sibling,
        Some("sibling".into()),
        /*agent_role*/ None,
        /*is_closed*/ false,
    );
    let stale_child = app_server
        .thread_read(child, /*include_turns*/ false)
        .await?;
    app.threads.pending_server_profiles.insert(
        grandchild,
        PermissionProfileSelection {
            profile_id: "server-only".into(),
            approval_policy: None,
            approvals_reviewer: None,
            display_label: "server-only".into(),
        },
    );
    app.close_agent_picker_thread(&mut tui, &mut app_server, child)
        .await?;
    assert_eq!(recorded_params(&requests, "thread/agent/close").len(), 1);
    assert_eq!(app.active_thread_id(), Some(grandchild));
    app.threads.pending_server_profiles.clear();
    app.close_agent_picker_thread(&mut tui, &mut app_server, root)
        .await?;
    assert_eq!(recorded_params(&requests, "thread/agent/close").len(), 1);
    // Highlight the middle row while another child is displayed.
    let params = app.agent_picker_selection_view_params(Some(/*value*/ 2));
    app.chat_widget.show_selection_view(params);
    app.close_agent_picker_thread(&mut tui, &mut app_server, child)
        .await?;
    assert_eq!(recorded_params(&requests, "thread/agent/close").len(), 2);
    assert!(recorded_params(&requests, "thread/archive").is_empty());
    assert_eq!(app.active_thread_id(), Some(root));
    assert!(
        !app.agents()
            .visible_threads()
            .iter()
            .any(|(id, _)| *id == child)
    );
    assert_eq!(app.chat_widget.active_view_id(), Some("agent-picker"));
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(2)
    );
    let completion = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = rx.recv().await.expect("app event channel");
            if matches!(&event, AppEvent::AgentPickerThreadsLoaded { .. }) {
                break event;
            }
        }
    })
    .await?;
    Box::pin(app.handle_event(&mut tui, &mut app_server, completion)).await?;
    assert!(
        !app.agents()
            .visible_threads()
            .iter()
            .any(|(id, _)| *id == grandchild)
    );
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(2),
        "refresh must keep the row when the selected descendant is removed"
    );
    insta::assert_snapshot!(
        "agent_picker_after_subtree_archive",
        crate::chatwidget::tests::helpers::render_bottom_popup(&app.chat_widget, /*width*/ 80)
    );
    assert_eq!(
        app.threads.thread_event_channels[&grandchild].attachment(),
        ThreadEventAttachment::ReplayOnly
    );
    assert!(
        !app_server
            .thread_read(child, /*include_turns*/ true)
            .await?
            .turns
            .is_empty()
    );
    let stale_request = app.agents_mut().begin_picker_refresh(root).unwrap();
    let revisions = app.agents().status_revision_snapshot();
    app.handle_agent_picker_visibility_notification(
        &app_server,
        &ServerNotification::ThreadArchived(
            codex_app_server_protocol::ThreadArchivedNotification {
                thread_id: child.to_string(),
            },
        ),
    );
    app.apply_agent_picker_thread_refresh(
        &app_server,
        root,
        stale_request,
        revisions,
        Ok(crate::app_event::AgentPickerThreadRefresh {
            threads: vec![stale_child],
            archived_threads: std::collections::HashMap::new(),
        }),
    );
    assert!(
        !app.agents()
            .visible_threads()
            .iter()
            .any(|(id, _)| *id == child)
    );

    let params = app.agent_picker_selection_view_params(Some(/*value*/ 2));
    app.chat_widget.show_selection_view(params);
    app.close_agent_picker_thread(&mut tui, &mut app_server, sibling)
        .await?;
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view("agent-picker"),
        Some(1),
        "archiving the last row must clamp to the last survivor"
    );

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn stop_agent_picker_thread_interrupts_only_selected_active_child_and_guards_stale_rows()
-> Result<()> {
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;

    let root = app_server
        .start_thread(&app.config)
        .await?
        .session
        .thread_id;
    let active_child = app_server
        .start_thread(&app.config)
        .await?
        .session
        .thread_id;
    let other_child = app_server
        .start_thread(&app.config)
        .await?
        .session
        .thread_id;
    let stale_child = app_server
        .start_thread(&app.config)
        .await?
        .session
        .thread_id;
    let idle_child = ThreadId::new();
    let closed_child = ThreadId::new();
    let untracked = ThreadId::new();

    app.bind_task_root(root);
    app.bind_thread_view(Some(root));
    for (id, name, is_closed) in [
        (root, None, false),
        (active_child, Some("Active"), false),
        (other_child, Some("Other"), false),
        (stale_child, Some("Stale"), false),
        (idle_child, Some("Idle"), false),
        (closed_child, Some("Closed"), true),
    ] {
        app.upsert_agent_picker_thread(
            id,
            name.map(str::to_string),
            Some("worker".to_string()),
            is_closed,
        );
    }

    // Seed active turns in local event stores for root, active_child, and other_child.
    for (id, turn_id) in [
        (root, "turn-root"),
        (active_child, "turn-active-child"),
        (other_child, "turn-other-child"),
    ] {
        app.ensure_thread_channel(id);
        app.enqueue_thread_notification(id, turn_started_notification(id, turn_id))
            .await?;
    }
    // Mark stale_child as running locally even though its backend thread has no active turn.
    app.agents_mut().mark_running(stale_child);

    let params = app.agent_picker_selection_view_params(/*selected*/ None);
    app.chat_widget.show_selection_view(params);

    // Root, idle, closed, and untracked rows must never emit turn/interrupt.
    for non_stoppable in [root, idle_child, closed_child, untracked] {
        app.stop_agent_picker_thread(&mut app_server, non_stoppable)
            .await;
    }
    assert!(
        recorded_params(&requests, "turn/interrupt").is_empty(),
        "root/idle/closed/untracked rows must not interrupt any turn"
    );

    // Stale running row whose turn already completed must not interrupt another turn
    // and must reconcile local running state to stopped.
    app.stop_agent_picker_thread(&mut app_server, stale_child)
        .await;
    assert!(
        recorded_params(&requests, "turn/interrupt").is_empty(),
        "stale row with no active backend turn must not send turn/interrupt"
    );
    assert!(
        !app.agents().get(&stale_child).unwrap().is_running,
        "stale running child should be reconciled to stopped"
    );

    // Active child sends turn/interrupt targeting exactly its threadId and active turnId.
    app.stop_agent_picker_thread(&mut app_server, active_child)
        .await;
    let interrupts = recorded_params(&requests, "turn/interrupt");
    assert_eq!(interrupts.len(), 1);
    assert_eq!(
        interrupts[0]["threadId"].as_str(),
        Some(active_child.to_string().as_str())
    );
    assert_eq!(interrupts[0]["turnId"].as_str(), Some("turn-active-child"));

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn close_agent_confirms_active_subtree_and_closes_idle_immediately() -> Result<()> {
    let (mut app, mut rx, _) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.start_fresh_session(
        &mut tui,
        &mut app_server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    let root = app.chat_widget.thread_id().expect("root thread started");
    app.bind_task_root(root);

    let make_child = |ts: &str, iso: &str, name: &str, parent: ThreadId, depth: i32| {
        ThreadId::from_string(
            &create_fake_parented_rollout_with_source(
                &app.config.codex_home,
                ts,
                iso,
                name,
                Some(&app.config.model_provider_id),
                /*git_info*/ None,
                RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id: parent,
                    depth,
                    agent_path: None,
                    agent_nickname: Some(name.into()),
                    agent_role: Some("worker".into()),
                }),
                root.into(),
                parent,
            )
            .expect("child rollout"),
        )
        .expect("child thread id")
    };

    let active_child = make_child(
        "2026-10-03T03-00-00",
        "2026-10-03T03:00:00Z",
        "active_child",
        root,
        /*depth*/ 1,
    );
    let parent_with_active_desc = make_child(
        "2026-10-03T03-00-01",
        "2026-10-03T03:00:01Z",
        "idle_parent",
        root,
        /*depth*/ 1,
    );
    let active_grandchild = make_child(
        "2026-10-03T03-00-02",
        "2026-10-03T03:00:02Z",
        "active_grandchild",
        parent_with_active_desc,
        /*depth*/ 2,
    );
    let idle_child = make_child(
        "2026-10-03T03-00-03",
        "2026-10-03T03:00:03Z",
        "idle_child",
        root,
        /*depth*/ 1,
    );

    for (id, parent, name) in [
        (active_child, root, "active_child"),
        (parent_with_active_desc, root, "idle_parent"),
        (
            active_grandchild,
            parent_with_active_desc,
            "active_grandchild",
        ),
        (idle_child, root, "idle_child"),
    ] {
        app_server
            .resume_thread(
                &app.local_settings,
                app.config.clone(),
                id,
                app.resume_model_settings(&app.config),
            )
            .await?;
        app.upsert_agent_picker_thread(
            id,
            Some(name.into()),
            Some("worker".into()),
            /*is_closed*/ false,
        );
        app.agents_mut().set_parent_thread(id, parent);
    }
    app.agents_mut().mark_running(active_child);
    app.agents_mut().mark_running(active_grandchild);
    while rx.try_recv().is_ok() {}

    // 1. Active child prompts for confirmation; Cancel sends no RPC and preserves work.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CloseAgentThread(active_child),
    ))
    .await?;
    assert_eq!(
        app.chat_widget.active_view_id(),
        Some("agent-picker-close-confirm")
    );
    assert!(
        recorded_params(&requests, "thread/agent/close").is_empty(),
        "opening confirmation must not close the active child yet"
    );
    let popup =
        crate::chatwidget::tests::helpers::render_bottom_popup(&app.chat_widget, /*width*/ 90);
    assert!(popup.contains("Close"), "{popup}");
    assert!(popup.contains("still active"), "{popup}");
    assert!(popup.contains("Cancel"), "{popup}");
    assert!(popup.contains("Close active subtree"), "{popup}");

    // Default selection is Cancel; pressing Enter dismisses without mutating backend state.
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_eq!(app.chat_widget.active_view_id(), None);
    assert!(rx.try_recv().is_err());
    assert!(recorded_params(&requests, "thread/agent/close").is_empty());
    assert!(!app.agents().get(&active_child).unwrap().is_closed);
    assert!(app.agents().get(&active_child).unwrap().is_running);

    // Confirming dispatches ConfirmCloseAgentThread with stable thread identity and closes it.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CloseAgentThread(active_child),
    ))
    .await?;
    assert_eq!(
        app.chat_widget.active_view_id(),
        Some("agent-picker-close-confirm")
    );
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Down));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Enter));
    let confirm_event = rx.try_recv().expect("expected confirmation event");
    assert!(matches!(
        confirm_event,
        AppEvent::ConfirmCloseAgentThread(id) if id == active_child
    ));
    Box::pin(app.handle_event(&mut tui, &mut app_server, confirm_event)).await?;
    assert_eq!(
        recorded_params(&requests, "thread/agent/close"),
        vec![serde_json::json!({ "threadId": active_child.to_string() })]
    );
    assert!(app.agents().get(&active_child).unwrap().is_closed);

    // 2. Idle parent with an active descendant also requires confirmation; Esc cancels safely.
    while rx.try_recv().is_ok() {}
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CloseAgentThread(parent_with_active_desc),
    ))
    .await?;
    assert_eq!(
        app.chat_widget.active_view_id(),
        Some("agent-picker-close-confirm")
    );
    let descendant_popup =
        crate::chatwidget::tests::helpers::render_bottom_popup(&app.chat_widget, /*width*/ 90);
    assert!(
        descendant_popup.contains("1 descendant"),
        "{descendant_popup}"
    );
    assert_eq!(recorded_params(&requests, "thread/agent/close").len(), 1);
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));
    assert_eq!(app.chat_widget.active_view_id(), Some("agent-picker"));
    assert!(rx.try_recv().is_err());
    assert_eq!(recorded_params(&requests, "thread/agent/close").len(), 1);
    assert!(
        !app.agents()
            .get(&parent_with_active_desc)
            .unwrap()
            .is_closed
    );

    // Confirming the idle parent with active descendant closes its subtree.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CloseAgentThread(parent_with_active_desc),
    ))
    .await?;
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Down));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Enter));
    let confirm_parent = rx.try_recv().expect("expected parent confirmation event");
    assert!(matches!(
        confirm_parent,
        AppEvent::ConfirmCloseAgentThread(id) if id == parent_with_active_desc
    ));
    Box::pin(app.handle_event(&mut tui, &mut app_server, confirm_parent)).await?;
    assert_eq!(
        recorded_params(&requests, "thread/agent/close"),
        vec![
            serde_json::json!({ "threadId": active_child.to_string() }),
            serde_json::json!({ "threadId": parent_with_active_desc.to_string() }),
        ]
    );
    assert!(
        app.agents()
            .get(&parent_with_active_desc)
            .unwrap()
            .is_closed
    );

    // 3. Idle child with no active descendants closes immediately without confirmation.
    while rx.try_recv().is_ok() {}
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CloseAgentThread(idle_child),
    ))
    .await?;
    assert_ne!(
        app.chat_widget.active_view_id(),
        Some("agent-picker-close-confirm")
    );
    assert_eq!(
        recorded_params(&requests, "thread/agent/close"),
        vec![
            serde_json::json!({ "threadId": active_child.to_string() }),
            serde_json::json!({ "threadId": parent_with_active_desc.to_string() }),
            serde_json::json!({ "threadId": idle_child.to_string() }),
        ]
    );
    assert!(app.agents().get(&idle_child).unwrap().is_closed);

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn cooperative_stop_reports_pending_queued_already_idle_closed_and_error_truthfully()
-> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let root = ThreadId::from_u128(/*value*/ 90);
    let queued_child = ThreadId::from_u128(/*value*/ 91);
    let idle_race_child = ThreadId::from_u128(/*value*/ 92);
    let closed_race_child = ThreadId::from_u128(/*value*/ 93);
    let error_child = ThreadId::from_u128(/*value*/ 94);
    app.bind_task_root(root);
    app.bind_thread_view(Some(root));
    for (id, name) in [
        (root, None),
        (queued_child, Some("Runner")),
        (idle_race_child, Some("Racing")),
        (closed_race_child, Some("Closing")),
        (error_child, Some("Failing")),
    ] {
        app.upsert_agent_picker_thread(
            id,
            name.map(str::to_string),
            Some("worker".to_string()),
            /*is_closed*/ false,
        );
        if id != root {
            app.agents_mut().set_parent_thread(id, root);
            app.agents_mut().mark_running(id);
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let sent_requests = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let sent_requests_server = Arc::clone(&sent_requests);
    let first_gate = Arc::new(Semaphore::new(/*permits*/ 0));
    let first_gate_server = Arc::clone(&first_gate);
    let first_seen = Arc::new(tokio::sync::Notify::new());
    let first_seen_server = Arc::clone(&first_seen);
    let queued_child_str = queued_child.to_string();
    let idle_race_child_str = idle_race_child.to_string();
    let closed_race_child_str = closed_race_child.to_string();
    let error_child_str = error_child.to_string();

    let proxy = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let websocket = accept_async(stream).await?;
        let (mut sink, mut source) = websocket.split();
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(message) = write_rx.recv().await {
                sink.send(message).await?;
            }
            Ok::<_, color_eyre::Report>(())
        });
        while let Some(frame) = source.next().await {
            let text = match frame? {
                Message::Text(text) => text,
                Message::Close(_) => break,
                _ => continue,
            };
            let request: serde_json::Value = serde_json::from_str(&text)?;
            let Some(method) = request["method"].as_str() else {
                continue;
            };
            if method == "initialize" {
                let response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": {
                        "userAgent": "codex-tui-test",
                        "codexHome": "/tmp/codex-tui-test"
                    }
                });
                write_tx
                    .send(Message::Text(response.to_string().into()))
                    .expect("test writer open");
            } else if method == "thread/agentMessage/send" {
                let params = request["params"].clone();
                sent_requests_server
                    .lock()
                    .expect("requests lock")
                    .push(params.clone());
                let thread_id = params["threadId"].as_str().unwrap_or_default().to_string();
                let request_id = request["id"].clone();
                let response_tx = write_tx.clone();
                if thread_id == queued_child_str {
                    let gate = Arc::clone(&first_gate_server);
                    let seen = Arc::clone(&first_seen_server);
                    tokio::spawn(async move {
                        seen.notify_one();
                        gate.acquire().await.expect("gate open").forget();
                        let response = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "result": {
                                "status": "queued",
                                "submissionId": "sub-wrap-1"
                            }
                        });
                        response_tx
                            .send(Message::Text(response.to_string().into()))
                            .expect("test writer open");
                    });
                } else if thread_id == idle_race_child_str {
                    let response = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "result": {
                            "status": "alreadyIdle",
                            "submissionId": null
                        }
                    });
                    response_tx
                        .send(Message::Text(response.to_string().into()))
                        .expect("test writer open");
                } else if thread_id == closed_race_child_str {
                    let response = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "result": {
                            "status": "closed",
                            "submissionId": null
                        }
                    });
                    response_tx
                        .send(Message::Text(response.to_string().into()))
                        .expect("test writer open");
                } else if thread_id == error_child_str {
                    let response = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {
                            "code": -32600,
                            "message": "connection does not own a root ancestor"
                        }
                    });
                    response_tx
                        .send(Message::Text(response.to_string().into()))
                        .expect("test writer open");
                }
            } else if method == "thread/list" {
                let response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": {
                        "data": [],
                        "nextCursor": null
                    }
                });
                write_tx
                    .send(Message::Text(response.to_string().into()))
                    .expect("test writer open");
            }
        }
        drop(write_tx);
        writer.await??;
        Ok::<_, color_eyre::Report>(())
    });

    let client = crate::connect_remote_app_server(crate::RemoteAppServerEndpoint::WebSocket {
        websocket_url,
        auth_token: None,
    })
    .await?;
    let mut app_server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        client,
        crate::app_server_session::ThreadParamsMode::Remote,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;

    let params = app.agent_picker_selection_view_params(Some(/*value*/ 1));
    app.chat_widget.show_selection_view(params);

    // 1. Trigger wrap-up on active child: row immediately shows truthful pending state,
    // picker stays open, and duplicate triggers while in flight do not send a second RPC.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CooperativeStopAgentThread(queued_child),
    ))
    .await?;
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), first_seen.notified()).await?;
    assert_eq!(app.chat_widget.active_view_id(), Some("agent-picker"));
    let pending_popup =
        crate::chatwidget::tests::helpers::render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(pending_popup.contains("wrap-up sending"), "{pending_popup}");
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CooperativeStopAgentThread(queued_child),
    ))
    .await?;
    assert_eq!(
        sent_requests.lock().expect("requests lock").len(),
        1,
        "in-flight wrap-up must deduplicate duplicate triggers"
    );

    // Release queued response -> row transitions to truthful `wrap-up queued` and picker stays open.
    first_gate.add_permits(/*n*/ 1);
    let queued_event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = app_event_rx.recv().await.expect("app event channel");
            if matches!(event, AppEvent::CooperativeStopAgentThreadFinished { .. }) {
                break event;
            }
        }
    })
    .await?;
    Box::pin(app.handle_event(&mut tui, &mut app_server, queued_event)).await?;
    assert_eq!(app.chat_widget.active_view_id(), Some("agent-picker"));
    let queued_popup =
        crate::chatwidget::tests::helpers::render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(queued_popup.contains("wrap-up queued"), "{queued_popup}");
    assert_eq!(
        sent_requests.lock().expect("requests lock")[0]["message"].as_str(),
        Some(crate::app::agent_picker_archive::COOPERATIVE_STOP_MESSAGE)
    );

    // Completing the child's turn clears the `wrap-up queued` indicator.
    app.enqueue_thread_notification(
        queued_child,
        turn_completed_notification(queued_child, "turn-1", TurnStatus::Completed),
    )
    .await?;
    assert_eq!(app.agents().wrap_up_state(&queued_child), None);

    // 2. Idle race response reconciles running state to idle without closing the picker.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CooperativeStopAgentThread(idle_race_child),
    ))
    .await?;
    let idle_event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = app_event_rx.recv().await.expect("app event channel");
            if matches!(event, AppEvent::CooperativeStopAgentThreadFinished { .. }) {
                break event;
            }
        }
    })
    .await?;
    Box::pin(app.handle_event(&mut tui, &mut app_server, idle_event)).await?;
    assert!(!app.agents().get(&idle_race_child).unwrap().is_running);
    assert!(!app.agents().get(&idle_race_child).unwrap().is_closed);
    assert_eq!(app.agents().wrap_up_state(&idle_race_child), None);

    // 3. Closed race response reconciles row to closed.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CooperativeStopAgentThread(closed_race_child),
    ))
    .await?;
    let closed_event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = app_event_rx.recv().await.expect("app event channel");
            if matches!(event, AppEvent::CooperativeStopAgentThreadFinished { .. }) {
                break event;
            }
        }
    })
    .await?;
    Box::pin(app.handle_event(&mut tui, &mut app_server, closed_event)).await?;
    assert!(app.agents().get(&closed_race_child).unwrap().is_closed);
    assert_eq!(app.agents().wrap_up_state(&closed_race_child), None);

    // 4. Error response clears pending state without falsely marking the child queued or idle.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CooperativeStopAgentThread(error_child),
    ))
    .await?;
    let error_event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = app_event_rx.recv().await.expect("app event channel");
            if matches!(event, AppEvent::CooperativeStopAgentThreadFinished { .. }) {
                break event;
            }
        }
    })
    .await?;
    Box::pin(app.handle_event(&mut tui, &mut app_server, error_event)).await?;
    assert!(app.agents().get(&error_child).unwrap().is_running);
    assert_eq!(app.agents().wrap_up_state(&error_child), None);

    // 5. Late Queued completion after the child already became idle must not re-mark wrap-up
    // queued or emit a stale queued toast; discovery running transitions also clear wrap-up state.
    app.agents_mut().set_wrap_up_state(
        error_child,
        Some(crate::multi_agents::AgentWrapUpState::Queued),
    );
    app.agents_mut()
        .set_running_from_discovery(error_child, /*is_running*/ false);
    assert_eq!(app.agents().wrap_up_state(&error_child), None);
    while app_event_rx.try_recv().is_ok() {}
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CooperativeStopAgentThreadFinished {
            scope_root: root,
            thread_id: error_child,
            result: Ok(codex_app_server_protocol::ThreadAgentMessageSendResponse {
                status: codex_app_server_protocol::ThreadAgentMessageSendStatus::Queued,
                submission_id: Some("sub-late".to_string()),
            }),
        },
    ))
    .await?;
    assert_eq!(app.agents().wrap_up_state(&error_child), None);
    let mut emitted_stale_toast = false;
    while let Ok(event) = app_event_rx.try_recv() {
        if matches!(event, AppEvent::InsertHistoryCell(_)) {
            emitted_stale_toast = true;
        }
    }
    assert!(
        !emitted_stale_toast,
        "stale Queued response after child finished must not emit a queued toast"
    );

    // 6. Late error for a prior turn does not clobber a newer turn's Queued state.
    app.agents_mut().mark_running(error_child);
    app.agents_mut().set_wrap_up_state(
        error_child,
        Some(crate::multi_agents::AgentWrapUpState::Queued),
    );
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CooperativeStopAgentThreadFinished {
            scope_root: root,
            thread_id: error_child,
            result: Err("stale error".to_string()),
        },
    ))
    .await?;
    assert_eq!(
        app.agents().wrap_up_state(&error_child),
        Some(crate::multi_agents::AgentWrapUpState::Queued)
    );

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn agent_picker_compact_and_shake_dispatch_maintenance_rpcs_with_truthful_feedback()
-> Result<()> {
    let (mut app, mut rx, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.start_fresh_session(
        &mut tui,
        &mut app_server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    let root = app.chat_widget.thread_id().expect("root thread started");
    app.bind_task_root(root);

    let child = ThreadId::from_string(
        &create_fake_parented_rollout_with_source(
            &app.config.codex_home,
            "2026-10-03T04-00-00",
            "2026-10-03T04:00:00Z",
            "worker",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
            RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root,
                depth: 1,
                agent_path: Some(codex_protocol::AgentPath::try_from("/root/worker").unwrap()),
                agent_nickname: Some("Worker".into()),
                agent_role: Some("worker".into()),
            }),
            root.into(),
            root,
        )
        .expect("child rollout"),
    )
    .expect("child thread id");

    app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            child,
            app.resume_model_settings(&app.config),
        )
        .await?;
    app.upsert_agent_picker_thread(
        child,
        Some("Worker".into()),
        Some("worker".into()),
        /*is_closed*/ false,
    );
    app.agents_mut().set_parent_thread(child, root);
    while rx.try_recv().is_ok() {}

    // 1. Shake dispatches `thread/shake/preview` using the `/shake` default `elide` mode.
    Box::pin(app.handle_event(&mut tui, &mut app_server, AppEvent::ShakeAgentThread(child)))
        .await?;
    assert_eq!(
        recorded_params(&requests, "thread/shake/preview"),
        vec![serde_json::json!({
            "threadId": child.to_string(),
            "mode": "elide",
        })]
    );

    // 2. Confirmed Shake dispatches `thread/shake/start` with mode and expectedFingerprint.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::ConfirmShakeAgentThread {
            thread_id: child,
            mode: codex_protocol::protocol::ShakeMode::Elide,
            expected_fingerprint: "deadbeef".to_string(),
        },
    ))
    .await?;
    assert_eq!(
        recorded_params(&requests, "thread/shake/start"),
        vec![serde_json::json!({
            "threadId": child.to_string(),
            "mode": "elide",
            "expectedFingerprint": "deadbeef",
        })]
    );

    // 3. Compact dispatches `thread/compact/start` for the selected child (never root).
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CompactAgentThread(root),
    ))
    .await?;
    assert!(
        recorded_params(&requests, "thread/compact/start").is_empty(),
        "root row must not dispatch subagent compact"
    );
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CompactAgentThread(child),
    ))
    .await?;
    assert_eq!(
        recorded_params(&requests, "thread/compact/start"),
        vec![serde_json::json!({
            "threadId": child.to_string(),
        })]
    );

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}
