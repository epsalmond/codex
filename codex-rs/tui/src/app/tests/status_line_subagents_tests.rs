use super::*;
use crate::bottom_pane::StatusLineItem;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::SubAgentActivityKind;
use pretty_assertions::assert_eq;

fn activity_notification(
    parent: ThreadId,
    child: ThreadId,
    path: &str,
    kind: SubAgentActivityKind,
) -> ServerNotification {
    ServerNotification::ItemCompleted(ItemCompletedNotification {
        content_token_count: None,
        thread_id: parent.to_string(),
        turn_id: "parent-turn".to_string(),
        completed_at_ms: 0,
        item: ThreadItem::untimed(ThreadItemPayload::SubAgentActivity {
            id: "activity".to_string(),
            kind,
            agent_thread_id: child.to_string(),
            agent_path: path.to_string(),
            model: None,
            reasoning_effort: None,
        }),
    })
}

fn rendered_count(app: &App) -> String {
    render_bottom_popup(&app.chat_widget, /*width*/ 80)
        .lines()
        .find(|line| line.contains("SubAgents:"))
        .expect("active subagent status line")
        .split(" · ")
        .next()
        .expect("count before contextual footer label")
        .trim()
        .to_string()
}

#[tokio::test]
async fn status_line_subagents_updates_during_parent_streaming() -> Result<()> {
    let mut app = make_test_app().await;
    let root = ThreadId::new();
    let child = ThreadId::new();
    app.primary_thread_id = Some(root);
    app.ensure_thread_channel(root);
    app.activate_thread_channel(root).await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget.setup_status_line(
        vec![StatusLineItem::ActiveSubagents],
        /*use_theme_colors*/ false,
    );
    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        turn_started_notification(root, "parent-turn"),
    )));
    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        agent_message_delta_notification(root, "parent-turn", "answer", "Parent is streaming."),
    )));
    assert!(app.chat_widget.has_active_agent_stream());

    app.enqueue_thread_notification(
        root,
        activity_notification(root, child, "/root/worker", SubAgentActivityKind::Started),
    )
    .await?;
    app.drain_active_thread_events(&mut tui).await?;
    let started = rendered_count(&app);
    assert_eq!(started, "SubAgents: 1/1");
    assert!(app.chat_widget.has_active_agent_stream());

    app.enqueue_thread_notification(
        root,
        activity_notification(root, child, "/root/worker", SubAgentActivityKind::Completed),
    )
    .await?;
    app.drain_active_thread_events(&mut tui).await?;
    let completed = rendered_count(&app);
    assert_eq!(completed, "SubAgents: 0/1");
    assert!(app.chat_widget.has_active_agent_stream());

    insta::assert_snapshot!(format!("{started}\n{completed}"), @"
    SubAgents: 1/1
    SubAgents: 0/1
    ");
    Ok(())
}

#[tokio::test]
async fn status_line_subagents_follows_restart_failure_and_close() -> Result<()> {
    let mut app = make_test_app().await;
    let root = ThreadId::new();
    let child = ThreadId::new();
    app.primary_thread_id = Some(root);
    app.bind_thread_view(Some(root));
    app.chat_widget.setup_status_line(
        vec![StatusLineItem::ActiveSubagents],
        /*use_theme_colors*/ false,
    );
    app.enqueue_thread_notification(
        root,
        activity_notification(root, child, "/root/worker", SubAgentActivityKind::Started),
    )
    .await?;
    app.enqueue_thread_notification(child, turn_started_notification(child, "turn-1"))
        .await?;
    app.enqueue_thread_notification(
        child,
        turn_completed_notification(child, "turn-1", TurnStatus::Completed),
    )
    .await?;
    assert_eq!(rendered_count(&app), "SubAgents: 0/1");

    // The same Interacted item accompanies trigger-turn followups and messages to idle agents.
    app.enqueue_thread_notification(
        root,
        activity_notification(
            root,
            child,
            "/root/worker",
            SubAgentActivityKind::Interacted,
        ),
    )
    .await?;
    assert_eq!(rendered_count(&app), "SubAgents: 0/1");
    app.enqueue_thread_notification(child, turn_started_notification(child, "turn-2"))
        .await?;
    assert_eq!(rendered_count(&app), "SubAgents: 1/1");
    app.enqueue_thread_notification(
        root,
        activity_notification(
            root,
            child,
            "/root/worker",
            SubAgentActivityKind::Interacted,
        ),
    )
    .await?;
    assert_eq!(rendered_count(&app), "SubAgents: 1/1");

    // Failed child turns need not publish a Completed activity item to the parent.
    app.enqueue_thread_notification(
        child,
        turn_completed_notification(child, "turn-2", TurnStatus::Failed),
    )
    .await?;
    assert_eq!(rendered_count(&app), "SubAgents: 0/1");
    app.enqueue_thread_notification(child, turn_started_notification(child, "turn-3"))
        .await?;
    assert_eq!(rendered_count(&app), "SubAgents: 1/1");
    // An idle child unloads with `thread/closed` but stays open until the backend's spawn
    // edges, re-read by the picker refresh, say it was closed.
    app.enqueue_thread_notification(child, thread_closed_notification(child))
        .await?;
    assert_eq!(rendered_count(&app), "SubAgents: 0/1");
    app.mark_agent_picker_thread_closed(child);
    assert_eq!(rendered_count(&app), "SubAgents: 0/0");
    Ok(())
}

#[tokio::test]
async fn status_line_subagents_keeps_root_counts_when_viewing_child() -> Result<()> {
    let mut app = make_test_app().await;
    let root = ThreadId::new();
    let child = ThreadId::new();
    let grandchild = ThreadId::new();
    let sibling = ThreadId::new();
    app.primary_thread_id = Some(root);
    app.bind_thread_view(Some(root));
    app.chat_widget.setup_status_line(
        vec![StatusLineItem::ActiveSubagents],
        /*use_theme_colors*/ false,
    );
    for (thread_id, path) in [
        (child, "/root/worker"),
        (grandchild, "/root/worker/nested"),
        (sibling, "/root/worker_other"),
    ] {
        app.enqueue_thread_notification(
            root,
            activity_notification(root, thread_id, path, SubAgentActivityKind::Started),
        )
        .await?;
    }
    assert_eq!(rendered_count(&app), "SubAgents: 3/3");
    app.bind_thread_view(Some(child));
    app.sync_active_agent_label();
    assert_eq!(rendered_count(&app), "SubAgents: 3/3");
    app.enqueue_thread_notification(
        grandchild,
        ServerNotification::ThreadStatusChanged(
            codex_app_server_protocol::ThreadStatusChangedNotification {
                thread_id: grandchild.to_string(),
                status: codex_app_server_protocol::ThreadStatus::SystemError,
            },
        ),
    )
    .await?;
    assert_eq!(rendered_count(&app), "SubAgents: 2/3");

    app.threads.agent_navigation.clear();
    app.primary_thread_id = Some(ThreadId::new());
    app.bind_thread_view(app.primary_thread_id);
    app.sync_active_agent_label();
    assert_eq!(rendered_count(&app), "SubAgents: 0/0");
    Ok(())
}

#[tokio::test]
async fn status_line_subagents_counts_waiting_owner_through_ready_error_and_restart() -> Result<()>
{
    let mut app = make_test_app().await;
    let server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let [root, child] = [900, 901].map(ThreadId::from_u128);
    app.primary_thread_id = Some(root);
    app.bind_thread_view(Some(root));
    app.upsert_agent_picker_thread(root, None, None, false);
    app.chat_widget.setup_status_line(
        vec![StatusLineItem::ActiveSubagents],
        /*use_theme_colors*/ false,
    );
    let mut stages = Vec::new();
    for notification in [
        activity_notification(root, child, "/root/worker", SubAgentActivityKind::Started),
        turn_started_notification(child, "work"),
        turn_completed_notification(child, "work", TurnStatus::Completed),
    ] {
        app.handle_app_server_event(
            &server,
            codex_app_server_client::AppServerEvent::ServerNotification(Box::new(notification)),
        )
        .await;
    }
    let list = |app: &mut App, jobs: Result<Vec<crate::multi_agents::AgentPendingJob>, String>| {
        let request = app
            .threads
            .agent_navigation
            .begin_pending_jobs_request(child);
        app.apply_agent_picker_pending_jobs(root, vec![(child, request, jobs)]);
    };
    let job = crate::multi_agents::AgentPendingJob {
        command: "Run focused checks".into(),
        started_at: 1,
        finished: false,
        wakes_owner: false,
    };
    list(&mut app, Ok(vec![job.clone(), job.clone()]));
    stages.push(rendered_count(&app));
    assert_eq!(
        stages.last().unwrap(),
        "SubAgents: 1/1 (0 working, 1 waiting)"
    );

    for finished in [false, true] {
        app.handle_app_server_event(
            &server,
            codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                ServerNotification::ThreadPendingCompletionsChanged(
                    codex_app_server_protocol::ThreadPendingCompletionsChangedNotification {
                        thread_id: child.to_string(),
                    },
                ),
            )),
        )
        .await;
        // Invalidations and transient list failures retain the last known owned work count.
        assert_eq!(
            rendered_count(&app),
            "SubAgents: 1/1 (0 working, 1 waiting)"
        );
        list(&mut app, Err("temporarily unavailable".into()));
        assert_eq!(
            rendered_count(&app),
            "SubAgents: 1/1 (0 working, 1 waiting)"
        );
        list(
            &mut app,
            Ok(vec![crate::multi_agents::AgentPendingJob {
                finished,
                ..job.clone()
            }]),
        );
        stages.push(rendered_count(&app));
    }
    // A running owner with retained pending work counts exactly once, as working.
    app.handle_app_server_event(
        &server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            turn_started_notification(child, "delivery"),
        )),
    )
    .await;
    stages.push(rendered_count(&app));
    assert_eq!(stages.last().unwrap(), "SubAgents: 1/1");
    app.handle_app_server_event(
        &server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            turn_completed_notification(child, "delivery", TurnStatus::Completed),
        )),
    )
    .await;
    list(&mut app, Ok(Vec::new()));
    stages.push(rendered_count(&app));
    assert_eq!(stages.last().unwrap(), "SubAgents: 0/1");
    insta::assert_snapshot!(stages.join("\n"), @"
    SubAgents: 1/1 (0 working, 1 waiting)
    SubAgents: 1/1 (0 working, 1 waiting)
    SubAgents: 1/1 (0 working, 1 waiting)
    SubAgents: 1/1
    SubAgents: 0/1
    ");
    Ok(())
}

#[tokio::test]
async fn status_line_subagents_clears_waiting_count_after_interrupted_child_job_retires()
-> Result<()> {
    let mut app = make_test_app().await;
    let server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let [root, child] = [910, 911].map(ThreadId::from_u128);
    app.primary_thread_id = Some(root);
    app.bind_thread_view(Some(root));
    app.upsert_agent_picker_thread(root, None, None, false);
    app.chat_widget.setup_status_line(
        vec![StatusLineItem::ActiveSubagents],
        /*use_theme_colors*/ false,
    );
    for notification in [
        activity_notification(root, child, "/root/worker", SubAgentActivityKind::Started),
        turn_started_notification(child, "interrupted-turn"),
        turn_completed_notification(child, "interrupted-turn", TurnStatus::Interrupted),
    ] {
        app.handle_app_server_event(
            &server,
            codex_app_server_client::AppServerEvent::ServerNotification(Box::new(notification)),
        )
        .await;
    }

    let apply_jobs = |app: &mut App, jobs: Vec<crate::multi_agents::AgentPendingJob>| {
        let request = app
            .threads
            .agent_navigation
            .begin_pending_jobs_request(child);
        app.apply_agent_picker_pending_jobs(root, vec![(child, request, Ok(jobs))]);
    };

    // While the interrupted child's yielded command is still running, count it as waiting and
    // keep it out of idle cleanup.
    apply_jobs(
        &mut app,
        vec![crate::multi_agents::AgentPendingJob {
            command: "sleep 12 && printf 'done\\n'".into(),
            started_at: 1,
            finished: false,
            wakes_owner: false,
        }],
    );
    assert_eq!(
        app.threads.agent_navigation.subagent_counts(Some(root)),
        crate::multi_agents::SubagentCounts {
            total: 1,
            running: 0,
            waiting: 1,
        }
    );
    assert_eq!(
        rendered_count(&app),
        "SubAgents: 1/1 (0 working, 1 waiting)"
    );
    assert!(
        app.threads
            .agent_navigation
            .idle_close_targets(root)
            .is_empty()
    );

    // Once the command finishes and core retires the unconsumable record, the change event and
    // empty pending list clear the waiting count and allow idle close.
    app.handle_app_server_event(
        &server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::ThreadPendingCompletionsChanged(
                codex_app_server_protocol::ThreadPendingCompletionsChangedNotification {
                    thread_id: child.to_string(),
                },
            ),
        )),
    )
    .await;
    apply_jobs(&mut app, Vec::new());
    assert_eq!(
        app.threads.agent_navigation.subagent_counts(Some(root)),
        crate::multi_agents::SubagentCounts {
            total: 1,
            running: 0,
            waiting: 0,
        }
    );
    assert_eq!(rendered_count(&app), "SubAgents: 0/1");
    assert_eq!(
        app.threads.agent_navigation.idle_close_targets(root),
        vec![child]
    );
    Ok(())
}
