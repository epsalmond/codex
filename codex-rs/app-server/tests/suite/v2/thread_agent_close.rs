use super::connection_handling_websocket::DEFAULT_READ_TIMEOUT;
use super::connection_handling_websocket::connect_websocket;
use super::connection_handling_websocket::read_error_for_id;
use super::connection_handling_websocket::read_jsonrpc_message;
use super::connection_handling_websocket::read_notification_for_method;
use super::connection_handling_websocket::read_response_for_id;
use super::connection_handling_websocket::send_initialize_request;
use super::connection_handling_websocket::send_request;
use super::connection_handling_websocket::spawn_websocket_server;
use super::connection_handling_websocket::start_thread;
use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::ThreadLoadedListResponse;
use codex_app_server_protocol::ThreadReadResponse;
use codex_features::Feature;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

fn body_contains(request: &wiremock::Request, needle: &str) -> bool {
    std::str::from_utf8(&request.body).is_ok_and(|body| body.contains(needle))
}

async fn mount_wake_fallback(server: &wiremock::MockServer) {
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(responses::sse(vec![
                    responses::ev_response_created("resp-fallback"),
                    responses::ev_assistant_message("msg-fallback", "ack"),
                    responses::ev_completed("resp-fallback"),
                ])),
        )
        .with_priority(/*priority*/ 10)
        .mount(server)
        .await;
}

async fn read_loaded_threads(
    ws: &mut super::connection_handling_websocket::WsClient,
    id: i64,
) -> Result<Vec<String>> {
    send_request(ws, "thread/loaded/list", id, Some(json!({}))).await?;
    let response = read_response_for_id(ws, id).await?;
    let loaded: ThreadLoadedListResponse = serde_json::from_value(response.result)?;
    Ok(loaded.data)
}

async fn start_turn(
    ws: &mut super::connection_handling_websocket::WsClient,
    id: i64,
    thread_id: &str,
    text: &str,
) -> Result<String> {
    send_request(
        ws,
        "turn/start",
        id,
        Some(json!({
            "threadId": thread_id,
            "input": [{"type": "text", "text": text}],
        })),
    )
    .await?;
    let response = read_response_for_id(ws, id).await?;
    response.result["turn"]["id"]
        .as_str()
        .context("turn/start response missing turn.id")
        .map(ToOwned::to_owned)
}

async fn wait_for_root_and_descendant_turns(
    ws: &mut super::connection_handling_websocket::WsClient,
    root_id: &str,
    root_turn_id: &str,
    expected_descendants: usize,
) -> Result<Vec<String>> {
    let mut root_done = false;
    let mut descendants = HashSet::new();
    timeout(DEFAULT_READ_TIMEOUT, async {
        while !root_done || descendants.len() < expected_descendants {
            let completed = read_notification_for_method(ws, "turn/completed").await?;
            let params = completed.params.context("turn/completed params")?;
            assert_eq!(
                params["turn"]["status"], "completed",
                "unexpected turn completion: {params}"
            );
            let thread_id = params["threadId"]
                .as_str()
                .context("turn/completed threadId")?
                .to_owned();
            if thread_id == root_id {
                if params["turn"]["id"].as_str() == Some(root_turn_id) {
                    root_done = true;
                }
            } else {
                descendants.insert(thread_id);
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(descendants.into_iter().collect())
}

async fn wait_for_turn_completed(
    ws: &mut super::connection_handling_websocket::WsClient,
    expected_turn_id: &str,
) -> Result<()> {
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed = read_notification_for_method(ws, "turn/completed").await?;
            let params = completed.params.context("turn/completed params")?;
            assert_eq!(
                params["turn"]["status"], "completed",
                "unexpected turn completion: {params}"
            );
            if params["turn"]["id"].as_str() == Some(expected_turn_id) {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await?
}

#[tokio::test]
async fn thread_agent_close_enforces_connection_ownership_and_rejects_roots() -> Result<()> {
    let server = responses::start_mock_server().await;
    let _root_spawn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Spawn worker tree") && !body_contains(request, "call-worker")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-root-1"),
            responses::ev_function_call_with_namespace(
                "call-worker",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"worker","message":"Spawn helper now","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-root-1"),
        ]),
    )
    .await;
    let _root_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "call-worker"),
        responses::sse(vec![
            responses::ev_response_created("resp-root-2"),
            responses::ev_assistant_message("msg-root", "root done"),
            responses::ev_completed("resp-root-2"),
        ]),
    )
    .await;
    let _worker_spawn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Spawn helper now") && !body_contains(request, "call-helper")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-worker-1"),
            responses::ev_function_call_with_namespace(
                "call-helper",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"helper","message":"Helper ready","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-worker-1"),
        ]),
    )
    .await;
    let _worker_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "call-helper"),
        responses::sse(vec![
            responses::ev_response_created("resp-worker-2"),
            responses::ev_assistant_message("msg-worker", "worker done"),
            responses::ev_completed("resp-worker-2"),
        ]),
    )
    .await;
    let _helper_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "Helper ready"),
        responses::sse(vec![
            responses::ev_response_created("resp-helper-1"),
            responses::ev_assistant_message("msg-helper", "helper done"),
            responses::ev_completed("resp-helper-1"),
        ]),
    )
    .await;
    mount_wake_fallback(&server).await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .enable_feature(Feature::MultiAgentV2)
        .disable_feature(Feature::CodeMode)
        .disable_feature(Feature::CodeModeOnly)
        .with_extra_config(
            "[agents]\nmax_depth = 2\n[agents.keeper]\ndescription = \"Persistent worker\"\nlifetime = \"persistent\"\n",
        )
        .write(codex_home.path())?;

    let (mut process, address) = spawn_websocket_server(codex_home.path()).await?;
    let mut owner = connect_websocket(address).await?;
    let mut other = connect_websocket(address).await?;
    send_initialize_request(&mut owner, /*id*/ 1, "ws-close-owner").await?;
    read_response_for_id(&mut owner, /*id*/ 1).await?;
    send_initialize_request(&mut other, /*id*/ 1, "ws-close-other").await?;
    read_response_for_id(&mut other, /*id*/ 1).await?;

    let root_a = start_thread(&mut owner, /*id*/ 2).await?;
    let turn_1 = start_turn(&mut owner, /*id*/ 3, &root_a, "Spawn worker tree").await?;
    let descendants = wait_for_root_and_descendant_turns(
        &mut owner, &root_a, &turn_1, /*expected_descendants*/ 2,
    )
    .await?;
    assert_eq!(descendants.len(), 2, "expected child and grandchild turns");

    // Identify child (parent == root_a) and grandchild (parent == child) via thread/read.
    let mut child = None;
    let mut grandchild = None;
    for (idx, id) in descendants.iter().enumerate() {
        let req_id = 10 + idx as i64;
        send_request(
            &mut owner,
            "thread/read",
            req_id,
            Some(json!({"threadId": id, "includeTurns": false})),
        )
        .await?;
        let resp = read_response_for_id(&mut owner, req_id).await?;
        let read: ThreadReadResponse = serde_json::from_value(resp.result)?;
        if read.thread.parent_thread_id.as_deref() == Some(root_a.as_str()) {
            child = Some(id.clone());
        } else {
            grandchild = Some(id.clone());
        }
    }
    let child = child.context("direct child of root_a")?;
    let grandchild = grandchild.context("grandchild of root_a")?;

    // 1. Unrelated connection with no owned threads is refused.
    send_request(
        &mut other,
        "thread/agent/close",
        /*id*/ 20,
        Some(json!({"threadId": child})),
    )
    .await?;
    let err = read_error_for_id(&mut other, /*id*/ 20).await?;
    assert_eq!(err.error.code, -32600);

    // 2. Cross-root connection owning a different root is refused.
    let root_b = start_thread(&mut other, /*id*/ 21).await?;
    assert_ne!(root_b, root_a);
    send_request(
        &mut other,
        "thread/agent/close",
        /*id*/ 22,
        Some(json!({"threadId": child})),
    )
    .await?;
    let err = read_error_for_id(&mut other, /*id*/ 22).await?;
    assert_eq!(err.error.code, -32600);

    // 3. Connection subscribed directly to the intermediate child (without owning root_a) is
    // refused from closing both child itself and child's descendant (grandchild).
    send_request(
        &mut other,
        "thread/resume",
        /*id*/ 23,
        Some(json!({"threadId": child})),
    )
    .await?;
    read_response_for_id(&mut other, /*id*/ 23).await?;
    send_request(
        &mut other,
        "thread/agent/close",
        /*id*/ 24,
        Some(json!({"threadId": child})),
    )
    .await?;
    let err = read_error_for_id(&mut other, /*id*/ 24).await?;
    assert_eq!(err.error.code, -32600);
    send_request(
        &mut other,
        "thread/agent/close",
        /*id*/ 25,
        Some(json!({"threadId": grandchild})),
    )
    .await?;
    let err = read_error_for_id(&mut other, /*id*/ 25).await?;
    assert_eq!(err.error.code, -32600);

    // 4. Even the owning connection cannot close a root thread via thread/agent/close.
    send_request(
        &mut owner,
        "thread/agent/close",
        /*id*/ 30,
        Some(json!({"threadId": root_a})),
    )
    .await?;
    let err = read_error_for_id(&mut owner, /*id*/ 30).await?;
    assert_eq!(err.error.code, -32600);
    assert!(
        err.error.message.contains("cannot close root thread"),
        "unexpected error: {}",
        err.error.message
    );

    // All refused attempts must leave root_a, child, and grandchild loaded.
    let loaded_before = read_loaded_threads(&mut owner, /*id*/ 31).await?;
    assert!(loaded_before.contains(&root_a));
    assert!(loaded_before.contains(&child));
    assert!(loaded_before.contains(&grandchild));

    // 5. Owning connection closes the child subtree cleanly, emitting closed and archived
    // notifications for both child and grandchild.
    send_request(
        &mut owner,
        "thread/agent/close",
        /*id*/ 32,
        Some(json!({"threadId": child})),
    )
    .await?;
    read_response_for_id(&mut owner, /*id*/ 32).await?;

    let expected_subtree = HashSet::from([child.clone(), grandchild.clone()]);
    let mut closed_ids = HashSet::new();
    let mut archived_ids = HashSet::new();
    timeout(DEFAULT_READ_TIMEOUT, async {
        while closed_ids != expected_subtree || archived_ids != expected_subtree {
            let msg = read_jsonrpc_message(&mut owner).await?;
            if let JSONRPCMessage::Notification(notification) = msg {
                let Some(thread_id) = notification
                    .params
                    .as_ref()
                    .and_then(|params| params.get("threadId"))
                    .and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                if notification.method == "thread/closed" && expected_subtree.contains(thread_id) {
                    closed_ids.insert(thread_id.to_owned());
                } else if notification.method == "thread/archived"
                    && expected_subtree.contains(thread_id)
                {
                    archived_ids.insert(thread_id.to_owned());
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    let loaded_after = read_loaded_threads(&mut owner, /*id*/ 33).await?;
    assert!(loaded_after.contains(&root_a));
    assert!(!loaded_after.contains(&child));
    assert!(!loaded_after.contains(&grandchild));

    // Archived history remains readable after close.
    send_request(
        &mut owner,
        "thread/read",
        /*id*/ 34,
        Some(json!({"threadId": child, "includeTurns": true})),
    )
    .await?;
    let read_resp = read_response_for_id(&mut owner, /*id*/ 34).await?;
    let read_child: ThreadReadResponse = serde_json::from_value(read_resp.result)?;
    assert!(!read_child.thread.turns.is_empty());

    process.kill().await?;
    Ok(())
}

#[tokio::test]
async fn thread_agent_close_releases_agent_slots_and_updates_list_agents() -> Result<()> {
    let server = responses::start_mock_server().await;

    // Turn 1: root spawns worker, worker spawns helper -> fills both slots (max_concurrent=3 -> 2).
    let _root_spawn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Fill slots") && !body_contains(request, "call-fill-worker")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-fill-root-1"),
            responses::ev_function_call_with_namespace(
                "call-fill-worker",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"worker","message":"Fill helper slot","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-fill-root-1"),
        ]),
    )
    .await;
    let _root_spawn_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "call-fill-worker") && !body_contains(request, "Try overflow")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-fill-root-2"),
            responses::ev_assistant_message("msg-fill-root", "slots filled"),
            responses::ev_completed("resp-fill-root-2"),
        ]),
    )
    .await;
    let _worker_spawn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Fill helper slot")
                && !body_contains(request, "call-fill-helper")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-fill-worker-1"),
            responses::ev_function_call_with_namespace(
                "call-fill-helper",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"helper","message":"Helper holds slot","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-fill-worker-1"),
        ]),
    )
    .await;
    // Hold both worker (after spawning helper) and helper mid-turn so both residency slots stay
    // actively occupied and non-evictable until `thread/agent/close` shuts the subtree down.
    let worker_held = Arc::new(Notify::new());
    let worker_held_signal = Arc::clone(&worker_held);
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .and(move |request: &wiremock::Request| {
            let matched = body_contains(request, "call-fill-helper");
            if matched {
                worker_held_signal.notify_one();
            }
            matched
        })
        .respond_with(
            responses::sse_response(responses::sse(vec![
                responses::ev_response_created("resp-fill-worker-2"),
                responses::ev_assistant_message("msg-fill-worker", "worker done"),
                responses::ev_completed("resp-fill-worker-2"),
            ]))
            .set_delay(Duration::from_secs(60)),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let helper_held = Arc::new(Notify::new());
    let helper_held_signal = Arc::clone(&helper_held);
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .and(move |request: &wiremock::Request| {
            let matched = body_contains(request, "Helper holds slot")
                && !body_contains(request, "call-fill-helper");
            if matched {
                helper_held_signal.notify_one();
            }
            matched
        })
        .respond_with(
            responses::sse_response(responses::sse(vec![
                responses::ev_response_created("resp-fill-helper-1"),
                responses::ev_assistant_message("msg-fill-helper", "helper done"),
                responses::ev_completed("resp-fill-helper-1"),
            ]))
            .set_delay(Duration::from_secs(60)),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;

    // Turn 2: root tries to spawn while full -> must hit agent thread limit.
    let _overflow_call = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Try overflow") && !body_contains(request, "call-overflow")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-overflow-1"),
            responses::ev_function_call_with_namespace(
                "call-overflow",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"overflow","message":"Blocked","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-overflow-1"),
        ]),
    )
    .await;
    let overflow_follow_up = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "call-overflow") && !body_contains(request, "Verify respawn")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-overflow-2"),
            responses::ev_assistant_message("msg-overflow", "hit limit"),
            responses::ev_completed("resp-overflow-2"),
        ]),
    )
    .await;

    // Turn 3 (after thread/agent/close): list_agents excludes closed subtree and respawn succeeds.
    let _respawn_call = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Verify respawn") && !body_contains(request, "call-list-after")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-after-1"),
            responses::ev_function_call_with_namespace(
                "call-list-after",
                "collaboration",
                "list_agents",
                r#"{}"#,
            ),
            responses::ev_function_call_with_namespace(
                "call-respawn",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"replacement","message":"Replacement ready","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-after-1"),
        ]),
    )
    .await;
    let respawn_follow_up = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "call-respawn"),
        responses::sse(vec![
            responses::ev_response_created("resp-after-2"),
            responses::ev_assistant_message("msg-after", "respawn succeeded"),
            responses::ev_completed("resp-after-2"),
        ]),
    )
    .await;
    let _replacement_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "Replacement ready"),
        responses::sse(vec![
            responses::ev_response_created("resp-replacement-1"),
            responses::ev_assistant_message("msg-replacement", "replacement done"),
            responses::ev_completed("resp-replacement-1"),
        ]),
    )
    .await;
    mount_wake_fallback(&server).await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .disable_feature(Feature::CodeMode)
        .disable_feature(Feature::CodeModeOnly)
        .with_extra_config(
            "[agents]\nmax_depth = 2\n[agents.keeper]\ndescription = \"Persistent worker\"\nlifetime = \"persistent\"\n[features.multi_agent_v2]\nenabled = true\nmax_concurrent_threads_per_session = 3\n",
        )
        .write(codex_home.path())?;

    let (mut process, address) = spawn_websocket_server(codex_home.path()).await?;
    let mut owner = connect_websocket(address).await?;
    send_initialize_request(&mut owner, /*id*/ 1, "ws-slot-owner").await?;
    read_response_for_id(&mut owner, /*id*/ 1).await?;

    let root = start_thread(&mut owner, /*id*/ 2).await?;
    let turn_1 = start_turn(&mut owner, /*id*/ 3, &root, "Fill slots").await?;
    // Wait for root's first turn to complete and for both worker and helper to be actively
    // mid-turn against the delayed mock responses, holding both residency slots.
    let mut root_done = false;
    let mut active_descendants = HashSet::new();
    timeout(DEFAULT_READ_TIMEOUT, async {
        while !root_done || active_descendants.len() < 2 {
            let msg = read_jsonrpc_message(&mut owner).await?;
            if let JSONRPCMessage::Notification(notification) = msg {
                let Some(params) = notification.params else {
                    continue;
                };
                if notification.method == "turn/completed"
                    && params["threadId"].as_str() == Some(root.as_str())
                    && params["turn"]["id"].as_str() == Some(turn_1.as_str())
                {
                    assert_eq!(
                        params["turn"]["status"], "completed",
                        "unexpected root turn completion: {params}"
                    );
                    root_done = true;
                } else if notification.method == "turn/started"
                    && let Some(thread_id) = params["threadId"].as_str()
                    && thread_id != root
                {
                    active_descendants.insert(thread_id.to_owned());
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    timeout(DEFAULT_READ_TIMEOUT, worker_held.notified()).await?;
    timeout(DEFAULT_READ_TIMEOUT, helper_held.notified()).await?;
    let descendants: Vec<String> = active_descendants.into_iter().collect();
    assert_eq!(descendants.len(), 2);

    let mut worker = None;
    for (idx, id) in descendants.iter().enumerate() {
        let req_id = 10 + idx as i64;
        send_request(
            &mut owner,
            "thread/read",
            req_id,
            Some(json!({"threadId": id, "includeTurns": false})),
        )
        .await?;
        let resp = read_response_for_id(&mut owner, req_id).await?;
        let read: ThreadReadResponse = serde_json::from_value(resp.result)?;
        if read.thread.parent_thread_id.as_deref() == Some(root.as_str()) {
            worker = Some(id.clone());
        }
    }
    let worker = worker.context("direct worker child")?;

    // Attempt overflow spawn while both slots are occupied.
    let turn_2 = start_turn(&mut owner, /*id*/ 20, &root, "Try overflow").await?;
    wait_for_turn_completed(&mut owner, &turn_2).await?;
    let overflow_output = overflow_follow_up
        .single_request()
        .function_call_output_text("call-overflow")
        .context("overflow tool output")?;
    assert!(
        overflow_output.contains("agent thread limit reached"),
        "expected agent thread limit error while slots are full, got: {overflow_output}"
    );

    // Close worker subtree via owner-checked thread/agent/close RPC.
    send_request(
        &mut owner,
        "thread/agent/close",
        /*id*/ 21,
        Some(json!({"threadId": worker})),
    )
    .await?;
    read_response_for_id(&mut owner, /*id*/ 21).await?;

    // Verify list_agents no longer lists closed subtree and a fresh agent spawn now succeeds.
    let turn_3 = start_turn(&mut owner, /*id*/ 22, &root, "Verify respawn").await?;
    wait_for_turn_completed(&mut owner, &turn_3).await?;

    let follow_up_req = respawn_follow_up.single_request();
    let list_output = follow_up_req
        .function_call_output_text("call-list-after")
        .context("list_agents tool output")?;
    assert!(
        !list_output.contains("/root/worker"),
        "closed worker must disappear from list_agents: {list_output}"
    );
    assert!(
        !list_output.contains("/root/worker/helper"),
        "closed helper must disappear from list_agents: {list_output}"
    );
    let respawn_output = follow_up_req
        .function_call_output_text("call-respawn")
        .context("respawn tool output")?;
    assert!(
        respawn_output.contains("/root/replacement"),
        "released slots must admit a replacement spawn, got: {respawn_output}"
    );

    process.kill().await?;
    Ok(())
}
