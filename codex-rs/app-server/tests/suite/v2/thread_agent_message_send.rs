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
use anyhow::bail;
use app_test_support::MockResponsesConfig;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::JSONRPCResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadAgentMessageSendResponse;
use codex_app_server_protocol::ThreadAgentMessageSendStatus;
use codex_app_server_protocol::ThreadLoadedListResponse;
use codex_app_server_protocol::ThreadReadResponse;
use codex_features::Feature;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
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

async fn read_response_or_bail(
    ws: &mut super::connection_handling_websocket::WsClient,
    id: i64,
) -> Result<JSONRPCResponse> {
    let target_id = RequestId::Integer(id);
    loop {
        match read_jsonrpc_message(ws).await? {
            JSONRPCMessage::Response(response) if response.id == target_id => return Ok(response),
            JSONRPCMessage::Error(error) if error.id == target_id => {
                bail!(
                    "unexpected JSON-RPC error for request {id}: {} ({})",
                    error.error.message,
                    error.error.code
                );
            }
            _ => {}
        }
    }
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

#[tokio::test]
async fn thread_agent_message_send_delivers_once_to_active_child_and_stays_idle_after_completion()
-> Result<()> {
    const WRAP_UP_TEXT: &str =
        "Please finish your current step, summarize your findings and current state, and stop.";
    let server = responses::start_mock_server().await;

    let _root_spawn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Spawn active worker")
                && !body_contains(request, "call-active-worker")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-root-1"),
            responses::ev_function_call_with_namespace(
                "call-active-worker",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"worker","message":"Start multi-step work","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-root-1"),
        ]),
    )
    .await;
    let _root_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "call-active-worker")
                && !body_contains(request, "Wrapped up cleanly")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-root-2"),
            responses::ev_assistant_message("msg-root", "worker spawned"),
            responses::ev_completed("resp-root-2"),
        ]),
    )
    .await;

    // Hold step 1 briefly so the test can send the cooperative wrap-up message while the child's
    // turn is guaranteed active; step 1 then calls `list_agents` so the child reaches its next
    // message boundary and drains the queued root-authored wrap-up instruction.
    let child_step1_started = Arc::new(Notify::new());
    let child_step1_signal = Arc::clone(&child_step1_started);
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .and(move |request: &wiremock::Request| {
            let matched = body_contains(request, "Start multi-step work")
                && !body_contains(request, "call-step-1");
            if matched {
                child_step1_signal.notify_one();
            }
            matched
        })
        .respond_with(
            responses::sse_response(responses::sse(vec![
                responses::ev_response_created("resp-worker-1"),
                responses::ev_function_call_with_namespace(
                    "call-step-1",
                    "collaboration",
                    "list_agents",
                    "{}",
                ),
                responses::ev_completed("resp-worker-1"),
            ]))
            .set_delay(Duration::from_secs(1)),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let step2_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let step2_bodies_capture = Arc::clone(&step2_bodies);
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .and(move |request: &wiremock::Request| {
            let matched = body_contains(request, "call-step-1");
            if matched && let Ok(body) = std::str::from_utf8(&request.body) {
                step2_bodies_capture
                    .lock()
                    .expect("capture lock")
                    .push(body.to_owned());
            }
            matched
        })
        .respond_with(responses::sse_response(responses::sse(vec![
            responses::ev_response_created("resp-worker-2"),
            responses::ev_assistant_message("msg-worker-2", "Wrapped up cleanly"),
            responses::ev_completed("resp-worker-2"),
        ])))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let root_wake_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let root_wake_capture = Arc::clone(&root_wake_bodies);
    let root_wake_seen = Arc::new(Notify::new());
    let root_wake_signal = Arc::clone(&root_wake_seen);
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .and(move |request: &wiremock::Request| {
            let matched = body_contains(request, "Wrapped up cleanly");
            if matched {
                if let Ok(body) = std::str::from_utf8(&request.body) {
                    root_wake_capture
                        .lock()
                        .expect("wake capture lock")
                        .push(body.to_owned());
                }
                root_wake_signal.notify_one();
            }
            matched
        })
        .respond_with(responses::sse_response(responses::sse(vec![
            responses::ev_response_created("resp-root-wake"),
            responses::ev_assistant_message("msg-root-wake", "received wrap-up report"),
            responses::ev_completed("resp-root-wake"),
        ])))
        .up_to_n_times(1)
        .mount(&server)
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
    send_initialize_request(&mut owner, /*id*/ 1, "ws-msg-owner").await?;
    read_response_for_id(&mut owner, /*id*/ 1).await?;

    let root_id = start_thread(&mut owner, /*id*/ 2).await?;
    let _root_turn_id = start_turn(&mut owner, /*id*/ 3, &root_id, "Spawn active worker").await?;

    // Wait until the child is actively executing step 1.
    timeout(DEFAULT_READ_TIMEOUT, child_step1_started.notified()).await?;

    // Discover the spawned child's thread ID while it is active using the stable loaded-list RPC.
    send_request(
        &mut owner,
        "thread/loaded/list",
        /*id*/ 4,
        Some(json!({})),
    )
    .await?;
    let loaded_resp = read_response_or_bail(&mut owner, /*id*/ 4).await?;
    let loaded: ThreadLoadedListResponse = serde_json::from_value(loaded_resp.result)?;
    let child_id = loaded
        .data
        .into_iter()
        .find(|id| id != &root_id)
        .context("expected spawned child in thread/loaded/list")?;

    // Queue cooperative wrap-up message while the child turn is active.
    send_request(
        &mut owner,
        "thread/agentMessage/send",
        /*id*/ 5,
        Some(json!({
            "threadId": child_id,
            "message": WRAP_UP_TEXT,
        })),
    )
    .await?;
    let send_resp = read_response_or_bail(&mut owner, /*id*/ 5).await?;
    let send_result: ThreadAgentMessageSendResponse = serde_json::from_value(send_resp.result)?;
    assert_eq!(send_result.status, ThreadAgentMessageSendStatus::Queued);
    assert!(
        send_result
            .submission_id
            .as_deref()
            .is_some_and(|id| !id.is_empty()),
        "queued response should include a submissionId"
    );

    // Wait for the child's active turn to complete and confirm its completion report wakes the root
    // through the existing lifecycle path.
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed = read_notification_for_method(&mut owner, "turn/completed").await?;
            let params = completed.params.context("turn/completed params")?;
            assert_eq!(
                params["turn"]["status"], "completed",
                "unexpected turn completion: {params}"
            );
            if params["threadId"].as_str() == Some(child_id.as_str()) {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    timeout(DEFAULT_READ_TIMEOUT, root_wake_seen.notified()).await?;
    assert!(
        !root_wake_bodies
            .lock()
            .expect("wake capture lock")
            .is_empty(),
        "expected child wrap-up completion to wake the root via existing lifecycle path"
    );

    // Verify the active child received the wrap-up instruction authored as `/root` exactly once
    // at its existing message boundary.
    let captured_step2 = step2_bodies.lock().expect("capture lock").clone();
    assert_eq!(
        captured_step2.len(),
        1,
        "expected exactly one post-tool model request for the child"
    );
    let step2_body = &captured_step2[0];
    assert_eq!(
        step2_body.matches(WRAP_UP_TEXT).count(),
        1,
        "expected wrap-up text exactly once in child model input: {step2_body}"
    );
    assert!(
        step2_body.contains("/root"),
        "expected root sender identity in child model input: {step2_body}"
    );

    // Idle race: now that the child completed its turn, sending again must report `alreadyIdle`
    // and must NOT start a new turn.
    let requests_before_idle_send = server.received_requests().await.unwrap_or_default().len();
    send_request(
        &mut owner,
        "thread/agentMessage/send",
        /*id*/ 6,
        Some(json!({
            "threadId": child_id,
            "message": WRAP_UP_TEXT,
        })),
    )
    .await?;
    let idle_resp = read_response_for_id(&mut owner, /*id*/ 6).await?;
    let idle_result: ThreadAgentMessageSendResponse = serde_json::from_value(idle_resp.result)?;
    assert_eq!(
        idle_result,
        ThreadAgentMessageSendResponse {
            status: ThreadAgentMessageSendStatus::AlreadyIdle,
            submission_id: None,
        }
    );

    // Give any accidental turn start a brief window, then confirm no new child request arrived.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let child_requests_after = server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .skip(requests_before_idle_send)
        .filter(|request| body_contains(request, WRAP_UP_TEXT))
        .count();
    assert_eq!(
        child_requests_after, 0,
        "idle child must not start a new turn after alreadyIdle response"
    );

    // Closing the child and sending again must report `closed`.
    send_request(
        &mut owner,
        "thread/agent/close",
        /*id*/ 7,
        Some(json!({"threadId": child_id})),
    )
    .await?;
    read_response_for_id(&mut owner, /*id*/ 7).await?;
    send_request(
        &mut owner,
        "thread/agentMessage/send",
        /*id*/ 8,
        Some(json!({
            "threadId": child_id,
            "message": WRAP_UP_TEXT,
        })),
    )
    .await?;
    let closed_resp = read_response_for_id(&mut owner, /*id*/ 8).await?;
    let closed_result: ThreadAgentMessageSendResponse = serde_json::from_value(closed_resp.result)?;
    assert_eq!(
        closed_result,
        ThreadAgentMessageSendResponse {
            status: ThreadAgentMessageSendStatus::Closed,
            submission_id: None,
        }
    );

    process.kill().await?;
    Ok(())
}

#[tokio::test]
async fn thread_agent_message_send_enforces_ownership_and_validates_params() -> Result<()> {
    let server = responses::start_mock_server().await;
    let _root_spawn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Spawn auth tree") && !body_contains(request, "call-auth-worker")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-auth-root-1"),
            responses::ev_function_call_with_namespace(
                "call-auth-worker",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"worker","message":"Spawn auth helper","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-auth-root-1"),
        ]),
    )
    .await;
    let _root_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "call-auth-worker"),
        responses::sse(vec![
            responses::ev_response_created("resp-auth-root-2"),
            responses::ev_assistant_message("msg-auth-root", "root done"),
            responses::ev_completed("resp-auth-root-2"),
        ]),
    )
    .await;
    let _worker_spawn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "Spawn auth helper")
                && !body_contains(request, "call-auth-helper")
        },
        responses::sse(vec![
            responses::ev_response_created("resp-auth-worker-1"),
            responses::ev_function_call_with_namespace(
                "call-auth-helper",
                "collaboration",
                "spawn_agent",
                r#"{"agent_type":"keeper","task_name":"helper","message":"Helper ready","fork_turns":"none"}"#,
            ),
            responses::ev_completed("resp-auth-worker-1"),
        ]),
    )
    .await;
    let _worker_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "call-auth-helper"),
        responses::sse(vec![
            responses::ev_response_created("resp-auth-worker-2"),
            responses::ev_assistant_message("msg-auth-worker", "worker done"),
            responses::ev_completed("resp-auth-worker-2"),
        ]),
    )
    .await;
    let _helper_done = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "Helper ready"),
        responses::sse(vec![
            responses::ev_response_created("resp-auth-helper-1"),
            responses::ev_assistant_message("msg-auth-helper", "helper done"),
            responses::ev_completed("resp-auth-helper-1"),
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
    send_initialize_request(&mut owner, /*id*/ 1, "ws-msg-auth-owner").await?;
    read_response_for_id(&mut owner, /*id*/ 1).await?;
    send_initialize_request(&mut other, /*id*/ 1, "ws-msg-auth-other").await?;
    read_response_for_id(&mut other, /*id*/ 1).await?;

    let root_a = start_thread(&mut owner, /*id*/ 2).await?;
    let turn_1 = start_turn(&mut owner, /*id*/ 3, &root_a, "Spawn auth tree").await?;
    let descendants = wait_for_root_and_descendant_turns(
        &mut owner, &root_a, &turn_1, /*expected_descendants*/ 2,
    )
    .await?;
    assert_eq!(descendants.len(), 2);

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
        "thread/agentMessage/send",
        /*id*/ 20,
        Some(json!({"threadId": child, "message": "wrap up"})),
    )
    .await?;
    let err = read_error_for_id(&mut other, /*id*/ 20).await?;
    assert_eq!(err.error.code, -32600);

    // 2. Cross-root connection owning a different root is refused.
    let root_b = start_thread(&mut other, /*id*/ 21).await?;
    assert_ne!(root_b, root_a);
    send_request(
        &mut other,
        "thread/agentMessage/send",
        /*id*/ 22,
        Some(json!({"threadId": child, "message": "wrap up"})),
    )
    .await?;
    let err = read_error_for_id(&mut other, /*id*/ 22).await?;
    assert_eq!(err.error.code, -32600);

    // 3. Connection subscribed directly to the intermediate child (without owning root_a) is
    // refused from messaging both child and grandchild.
    send_request(
        &mut other,
        "thread/resume",
        /*id*/ 23,
        Some(json!({"threadId": child})),
    )
    .await?;
    read_response_for_id(&mut other, /*id*/ 23).await?;
    for (req_id, target) in [(24, &child), (25, &grandchild)] {
        send_request(
            &mut other,
            "thread/agentMessage/send",
            req_id,
            Some(json!({"threadId": target, "message": "wrap up"})),
        )
        .await?;
        let err = read_error_for_id(&mut other, req_id).await?;
        assert_eq!(err.error.code, -32600);
    }

    // 4. Even the owning connection cannot target a root thread via thread/agentMessage/send.
    send_request(
        &mut owner,
        "thread/agentMessage/send",
        /*id*/ 30,
        Some(json!({"threadId": root_a, "message": "wrap up"})),
    )
    .await?;
    let err = read_error_for_id(&mut owner, /*id*/ 30).await?;
    assert_eq!(err.error.code, -32600);
    assert!(
        err.error
            .message
            .contains("cannot send agent message to root thread"),
        "unexpected error: {}",
        err.error.message
    );

    // 5. Validation: blank message, oversized message, and unknown fields are rejected.
    send_request(
        &mut owner,
        "thread/agentMessage/send",
        /*id*/ 31,
        Some(json!({"threadId": child, "message": "   \n\t  "})),
    )
    .await?;
    let err = read_error_for_id(&mut owner, /*id*/ 31).await?;
    assert_eq!(err.error.code, -32602);

    let oversized = "x".repeat(16 * 1024 + 1);
    send_request(
        &mut owner,
        "thread/agentMessage/send",
        /*id*/ 32,
        Some(json!({"threadId": child, "message": oversized})),
    )
    .await?;
    let err = read_error_for_id(&mut owner, /*id*/ 32).await?;
    assert_eq!(err.error.code, -32602);

    send_request(
        &mut owner,
        "thread/agentMessage/send",
        /*id*/ 33,
        Some(json!({"threadId": child, "message": "wrap up", "unexpected": true})),
    )
    .await?;
    let err = read_error_for_id(&mut owner, /*id*/ 33).await?;
    assert_eq!(err.error.code, -32600);

    // 6. Owning connection succeeds for owned grandchild (currently idle -> alreadyIdle).
    send_request(
        &mut owner,
        "thread/agentMessage/send",
        /*id*/ 34,
        Some(json!({"threadId": grandchild, "message": "wrap up"})),
    )
    .await?;
    let resp = read_response_for_id(&mut owner, /*id*/ 34).await?;
    let result: ThreadAgentMessageSendResponse = serde_json::from_value(resp.result)?;
    assert_eq!(result.status, ThreadAgentMessageSendStatus::AlreadyIdle);
    assert_eq!(result.submission_id, None);

    process.kill().await?;
    Ok(())
}
