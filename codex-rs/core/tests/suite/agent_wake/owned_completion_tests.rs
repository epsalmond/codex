use super::*;
use codex_protocol::protocol::AgentStatus;
use core_test_support::TestTargetOs;
use core_test_support::responses::mount_response_once_match;
use core_test_support::responses::sse_response;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_wine_exec;
use core_test_support::test_target_os;
use pretty_assertions::assert_eq;
use test_case::test_case;

async fn wait_for_pending_completions<F>(child: &CodexThread, predicate: F)
where
    F: Fn(&[codex_core::PendingCompletionInfo]) -> bool,
{
    let mut updates = child.subscribe_pending_completions();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        updates.borrow_and_update();
        let pending = child.list_pending_completions().await;
        if predicate(&pending) {
            return;
        }
        timeout_at(deadline, updates.changed())
            .await
            .unwrap_or_else(|err| {
                panic!("timed out waiting for pending completions update ({err}); last={pending:?}")
            })
            .expect("pending completions channel closed");
    }
}

fn release_helper_cmd() -> &'static str {
    match test_target_os() {
        TestTargetOs::Windows => {
            "for ($i=0; $i -lt 300; $i++) { if (Test-Path async-release) { echo child-terminal; exit 0 }; Start-Sleep -Milliseconds 50 }; exit 9"
        }
        TestTargetOs::Linux | TestTargetOs::MacOs => {
            "for i in {1..300}; do if test -f async-release; then echo child-terminal; exit 0; fi; sleep 0.05; done; exit 9"
        }
    }
}

#[test_case(false; "live_producer")]
#[test_case(true; "pending_terminal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_retains_owned_helper_until_one_terminal_report(evict_pending: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "basic PowerShell execution through Wine is unavailable"
    );
    let server = start_mock_server().await;
    let polling = if evict_pending {
        // An unassigned V2 child retains its finished completion for its next explicit turn
        // instead of retiring it when a wake assignment ends (#334).
        AgentPolling::Enabled
    } else {
        AgentPolling::Disabled
    };
    let test = test_codex()
        .with_model("koffing")
        .with_config(move |config| {
            configure_multi_agent(config, Some(polling));
            config
                .features
                .enable(Feature::AsyncProcessCompletion)
                .expect("test config should allow feature update");
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
            if evict_pending {
                // Keep the polling child open after its initial turn so it retains its
                // finished completion for a follow-up turn instead of auto-closing as a task.
                config.agent_roles.insert(
                    "default".to_string(),
                    AgentRoleConfig {
                        lifetime: Some(AgentLifetime::Persistent),
                        ..Default::default()
                    },
                );
            }
        })
        .build_with_auto_env(&server)
        .await?;
    let root = test.session_configured.thread_id;
    mount_spawn_then_status(&server, root).await;
    mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ true, root_before_report),
        sse(vec![
            ev_response_created("root-idle"),
            ev_assistant_message("root-idle-msg", "worker running"),
            ev_completed("root-idle"),
        ]),
    )
    .await;
    let cmd = release_helper_cmd();
    mount_sse_once_match(
        &server,
        from_thread(
            root,
            /*is_root*/ false,
            |body| !body.contains("child-finite"),
        ),
        sse(vec![
            ev_response_created("child-launch"),
            ev_function_call(
                "child-finite",
                "exec_command",
                &json!({"cmd":cmd, "yield_time_ms":250}).to_string(),
            ),
            ev_completed("child-launch"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ false, |body| {
            body.contains("child-finite") && !body.contains("async_tool_completion")
        }),
        sse(vec![
            ev_response_created("child-idle"),
            ev_assistant_message("child-idle-msg", "helper running"),
            ev_completed("child-idle"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        from_thread(
            root,
            /*is_root*/ false,
            |body| body.contains("async_tool_completion"),
        ),
        sse(vec![
            ev_response_created("child-wake"),
            ev_assistant_message("child-done-msg", "child done"),
            ev_completed("child-wake"),
        ]),
    )
    .await;
    if !evict_pending {
        mount_sse_once_match(
            &server,
            from_thread(
                root,
                /*is_root*/ true,
                |body| body.contains(FINAL_ANSWER),
            ),
            sse(vec![
                ev_response_created("root-wake"),
                ev_assistant_message("root-done-msg", "integrated"),
                ev_completed("root-wake"),
            ]),
        )
        .await;
    }
    mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ true, |body| {
            body.contains("pressure") && !body.contains("pressure-spawn")
        }),
        sse(vec![
            ev_response_created("pressure"),
            ev_function_call_with_namespace(
                "pressure-spawn",
                NAMESPACE,
                "spawn_agent",
                &json!({"message":"pressure task", "task_name":"pressure"}).to_string(),
            ),
            ev_completed("pressure"),
        ]),
    )
    .await;
    let pressure = mount_sse_once_match(
        &server,
        from_thread(
            root,
            /*is_root*/ true,
            |body| body.contains("pressure-spawn"),
        ),
        sse(vec![
            ev_response_created("pressure-result"),
            ev_assistant_message("pressure-msg", "pressure observed"),
            ev_completed("pressure-result"),
        ]),
    )
    .await;
    test.submit_turn(ROOT_PROMPT).await?;
    let child_id = test
        .thread_manager
        .list_thread_ids()
        .await
        .into_iter()
        .find(|id| *id != root)
        .expect("root should have spawned a child thread");
    let child = test.thread_manager.get_thread(child_id).await?;
    wait_for_turn_complete(&child).await;
    if evict_pending {
        assert_eq!(
            child.agent_status().await,
            AgentStatus::Completed(Some("helper running".to_owned()))
        );
    } else {
        assert_eq!(child.agent_status().await, AgentStatus::Waiting);
    }
    assert_eq!(root_request_bodies(&server, root).await.len(), 2);
    // Residency pressure must not shut down the owner of its in-memory producer/store.
    if !evict_pending {
        test.submit_text_turn("pressure").await?;
        assert!(test.thread_manager.get_thread(child_id).await.is_ok());
    }
    test.fs()
        .write_file(
            &test.workspace_path_uri("async-release")?,
            Vec::new(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    if evict_pending {
        wait_for_event(
            &child,
            |event| matches!(event, EventMsg::ExecCommandEnd(end) if end.call_id == "child-finite"),
        )
        .await;
        wait_for_pending_completions(&child, |pending| {
            pending.len() == 1 && pending[0].call_id == "child-finite" && pending[0].ready
        })
        .await;
        test.submit_text_turn("pressure").await?;
        assert!(test.thread_manager.get_thread(child_id).await.is_ok());
        assert!(
            pressure
                .single_request()
                .function_call_output("pressure-spawn")
                .to_string()
                .contains("limit")
        );
        // The retained completion remains deliverable to the child's next explicit turn.
        submit_user_text(&child, "collect pending terminal completion").await;
        wait_for_turn_complete(&child).await;
        assert!(child.list_pending_completions().await.is_empty());
        let bodies = server
            .received_requests()
            .await
            .expect("mock server should record requests")
            .iter()
            .filter_map(request_json)
            .collect::<Vec<_>>();
        let child_bodies = bodies
            .iter()
            .filter(|body| request_thread_id(body) == Some(child_id.to_string().as_str()))
            .collect::<Vec<_>>();
        assert_eq!(child_bodies.len(), 3);
        let terminal = child_bodies[2]["input"]
            .as_array()
            .expect("child request input should be an array")
            .iter()
            .find(|item| {
                item["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("<async_tool_completion>"))
            })
            .expect("child follow-up request should carry the retained async completion");
        assert!(terminal.to_string().contains("child-terminal"));
        assert!(terminal.to_string().contains(&child_id.to_string()));
        child.shutdown_and_wait().await?;
        test.codex.shutdown_and_wait().await?;
        return Ok(());
    }
    wait_for_turn_complete(&child).await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    wait_for_turn_complete(&test.codex).await;
    let bodies = server
        .received_requests()
        .await
        .expect("mock server should record requests")
        .iter()
        .filter_map(request_json)
        .collect::<Vec<_>>();
    let child_bodies = bodies
        .iter()
        .filter(|body| request_thread_id(body) == Some(child_id.to_string().as_str()))
        .collect::<Vec<_>>();
    assert_eq!(child_bodies.len(), 3);
    let terminal = child_bodies[2]["input"]
        .as_array()
        .expect("child request input should be an array")
        .iter()
        .find(|item| {
            item["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("<async_tool_completion>"))
        })
        .expect("child request should carry the async completion");
    assert!(terminal.to_string().contains("child-terminal"));
    assert!(terminal.to_string().contains(&child_id.to_string()));
    let root_bodies = root_request_bodies(&server, root).await;
    assert_eq!(root_bodies.len(), 5);
    assert_eq!(
        agent_message_texts(&root_bodies[4])
            .iter()
            .filter(|text| text.contains("child done"))
            .count(),
        1
    );
    assert!(
        pressure
            .single_request()
            .function_call_output("pressure-spawn")
            .to_string()
            .contains("limit")
    );
    Ok(())
}

/// An interrupted wake-mode child keeps its resident slot while its background helper is still
/// running, then retires the unconsumable finished record on exit (#334) so pressure can evict it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_child_retains_running_helper_then_allows_eviction_after_exit() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "basic PowerShell execution through Wine is unavailable"
    );
    let server = start_mock_server().await;
    let test = test_codex()
        .with_model("koffing")
        .with_config(|config| {
            configure_multi_agent(config, Some(AgentPolling::Disabled));
            config
                .features
                .enable(Feature::AsyncProcessCompletion)
                .expect("test config should allow feature update");
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
        })
        .build_with_auto_env(&server)
        .await?;
    let root = test.session_configured.thread_id;
    mount_spawn_then_status(&server, root).await;
    mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ true, root_before_report),
        sse(vec![
            ev_response_created("root-idle"),
            ev_assistant_message("root-idle-msg", "worker running"),
            ev_completed("root-idle"),
        ]),
    )
    .await;
    let cmd = release_helper_cmd();
    mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ false, |body| {
            body.contains("do the work") && !body.contains("child-finite")
        }),
        sse(vec![
            ev_response_created("child-launch"),
            ev_function_call(
                "child-finite",
                "exec_command",
                &json!({"cmd":cmd, "yield_time_ms":250}).to_string(),
            ),
            ev_completed("child-launch"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ false, |body| {
            body.contains("child-finite") && !body.contains("async_tool_completion")
        }),
        sse(vec![
            ev_response_created("child-idle"),
            ev_assistant_message("child-idle-msg", "helper running"),
            ev_completed("child-idle"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        from_thread(
            root,
            /*is_root*/ true,
            |body| body.contains(FINAL_ANSWER),
        ),
        sse(vec![
            ev_response_created("root-interrupted-wake"),
            ev_assistant_message("root-interrupted-msg", "interruption accepted"),
            ev_completed("root-interrupted-wake"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ true, |body| {
            body.contains("pressure-while-running") && !body.contains("pressure-running-spawn")
        }),
        sse(vec![
            ev_response_created("pressure-running"),
            ev_function_call_with_namespace(
                "pressure-running-spawn",
                NAMESPACE,
                "spawn_agent",
                &json!({"message":"blocked pressure task", "task_name":"pressure_running"})
                    .to_string(),
            ),
            ev_completed("pressure-running"),
        ]),
    )
    .await;
    let pressure_running = mount_sse_once_match(
        &server,
        from_thread(
            root,
            /*is_root*/ true,
            |body| body.contains("pressure-running-spawn"),
        ),
        sse(vec![
            ev_response_created("pressure-running-result"),
            ev_assistant_message("pressure-running-msg", "running child retained"),
            ev_completed("pressure-running-result"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ true, |body| {
            body.contains("pressure-after-exit") && !body.contains("pressure-after-exit-spawn")
        }),
        sse(vec![
            ev_response_created("pressure-after-exit"),
            ev_function_call_with_namespace(
                "pressure-after-exit-spawn",
                NAMESPACE,
                "spawn_agent",
                &json!({"message":"evicting pressure task", "task_name":"pressure_after_exit"})
                    .to_string(),
            ),
            ev_completed("pressure-after-exit"),
        ]),
    )
    .await;
    let pressure_after_exit = mount_sse_once_match(
        &server,
        from_thread(root, /*is_root*/ true, |body| {
            body.contains("pressure-after-exit-spawn")
        }),
        sse(vec![
            ev_response_created("pressure-after-exit-result"),
            ev_assistant_message("pressure-after-exit-msg", "evicted after retirement"),
            ev_completed("pressure-after-exit-result"),
        ]),
    )
    .await;
    mount_response_once_match(
        &server,
        from_thread(
            root,
            /*is_root*/ false,
            |body| body.contains("evicting pressure task"),
        ),
        sse_response(sse(vec![
            ev_response_created("replacement-child"),
            ev_assistant_message("replacement-child-msg", "replacement done"),
            ev_completed("replacement-child"),
        ]))
        .set_delay(Duration::from_secs(1)),
    )
    .await;
    mount_sse_once_match(
        &server,
        from_thread(
            root,
            /*is_root*/ true,
            |body| body.contains("replacement done"),
        ),
        sse(vec![
            ev_response_created("root-replacement-wake"),
            ev_assistant_message("root-replacement-msg", "replacement accepted"),
            ev_completed("root-replacement-wake"),
        ]),
    )
    .await;

    test.submit_turn(ROOT_PROMPT).await?;
    let child_id = test
        .thread_manager
        .list_thread_ids()
        .await
        .into_iter()
        .find(|id| *id != root)
        .expect("root should have spawned a child thread");
    let child = test.thread_manager.get_thread(child_id).await?;
    wait_for_turn_complete(&child).await;
    assert_eq!(child.agent_status().await, AgentStatus::Waiting);

    child.submit(Op::Interrupt).await?;
    wait_for_event(
        &child,
        |event| matches!(event, EventMsg::AgentWakeupsUpdated(update) if update.paused),
    )
    .await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    wait_for_turn_complete(&test.codex).await;

    // While the interrupted child's helper is still running, residency pressure cannot evict it.
    test.submit_text_turn("pressure-while-running").await?;
    assert!(test.thread_manager.get_thread(child_id).await.is_ok());
    assert!(
        pressure_running
            .single_request()
            .function_call_output("pressure-running-spawn")
            .to_string()
            .contains("limit")
    );

    // Once the helper exits, the unconsumable finished record retires and pressure can evict it.
    test.fs()
        .write_file(
            &test.workspace_path_uri("async-release")?,
            Vec::new(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    wait_for_event(
        &child,
        |event| matches!(event, EventMsg::ExecCommandEnd(end) if end.call_id == "child-finite"),
    )
    .await;
    wait_for_pending_completions(&child, <[_]>::is_empty).await;

    test.submit_text_turn("pressure-after-exit").await?;
    assert!(test.thread_manager.get_thread(child_id).await.is_err());
    assert!(
        !pressure_after_exit
            .single_request()
            .function_call_output("pressure-after-exit-spawn")
            .to_string()
            .contains("limit")
    );
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    wait_for_turn_complete(&test.codex).await;
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
