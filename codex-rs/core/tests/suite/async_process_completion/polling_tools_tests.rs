//! Empty `write_stdin` polls under automatic completion: the model's polls of a session whose
//! result is delivered automatically are refused, while input, TTY polls, and polls from inside a
//! Code Mode cell keep working.
use super::*;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_custom_tool_call;
use pretty_assertions::assert_eq;

const REFUSAL: &str =
    "session 1000 is running; its exit status and output tail will be delivered automatically.";

fn stdin_response(id: &str, args: &Value) -> String {
    sse(vec![
        ev_response_created(id),
        ev_function_call(id, "write_stdin", &args.to_string()),
        ev_completed(id),
    ])
}

fn function_output(request: &ResponsesRequest, call_id: &str) -> String {
    request
        .function_call_output_content_and_success(call_id)
        .and_then(|(content, _)| content)
        .unwrap_or_else(|| panic!("missing output for {call_id}"))
}

fn write_stdin_chars_description(request: &ResponsesRequest) -> String {
    request.body_json()["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["name"] == "write_stdin")
        .and_then(|tool| tool["parameters"]["properties"]["chars"]["description"].as_str())
        .expect("write_stdin chars description")
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_stdin_empty_poll_refused_under_automatic_completion() -> Result<()> {
    skip_if_target_windows!(Ok(()), "uses a POSIX-only command fixture");
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    let requests = mount_sse_sequence(
        &server,
        vec![
            tool_response(
                "start",
                &json!({ "cmd": "while [ ! -f never-release ]; do sleep 0.05; done; echo late", "yield_time_ms": 250 }),
            ),
            stdin_response(
                "poll",
                &json!({ "session_id": 1000, "chars": "", "yield_time_ms": 5000 }),
            ),
            assistant_response("done"),
        ],
    )
    .await;

    let started = std::time::Instant::now();
    submit_unified_exec_turn(&test, "poll the session", PermissionProfile::Disabled).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = requests.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        !write_stdin_chars_description(&requests[0]).contains("retrieves session output"),
        "the model-facing spec must not offer empty polls"
    );
    assert_eq!(function_output(&requests[2], "poll"), REFUSAL);
    // The refusal returns at once instead of waiting out the poll's yield time.
    assert!(started.elapsed() < Duration::from_secs(5));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_stdin_input_and_tty_poll_still_work_under_automatic_completion() -> Result<()> {
    skip_if_target_windows!(Ok(()), "uses a POSIX-only command fixture");
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    let requests = mount_sse_sequence(
        &server,
        vec![
            // Session 1000 has automatic delivery; non-empty input is not refused, it reaches
            // the session's usual closed-stdin handling.
            tool_response(
                "pipe",
                &json!({ "cmd": "while [ ! -f never-release ]; do sleep 0.05; done", "yield_time_ms": 250 }),
            ),
            stdin_response(
                "pipe-input",
                &json!({ "session_id": 1000, "chars": "hello\n", "yield_time_ms": 250 }),
            ),
            // TTY session 1001 has no automatic delivery, so it takes input and empty polls.
            tool_response(
                "tty",
                &json!({
                    "cmd": "read line; sleep 1; echo tty-got:$line",
                    "yield_time_ms": 250,
                    "tty": true,
                }),
            ),
            stdin_response(
                "tty-input",
                &json!({ "session_id": 1001, "chars": "hello\n", "yield_time_ms": 250 }),
            ),
            stdin_response(
                "tty-poll",
                &json!({ "session_id": 1001, "chars": "", "yield_time_ms": 5000 }),
            ),
            assistant_response("done"),
        ],
    )
    .await;

    submit_unified_exec_turn(&test, "use both sessions", PermissionProfile::Disabled).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = requests.requests();
    assert_eq!(requests.len(), 6);
    let pipe_input = function_output(&requests[2], "pipe-input");
    assert!(pipe_input.contains("stdin is closed"), "{pipe_input}");
    assert!(
        !pipe_input.contains("delivered automatically"),
        "{pipe_input}"
    );
    let tty_poll = function_output(&requests[5], "tty-poll");
    assert!(tty_poll.contains("tty-got:hello"), "{tty_poll}");
    assert!(!tty_poll.contains("delivered automatically"), "{tty_poll}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_write_stdin_empty_poll_still_works_under_automatic_completion() -> Result<()> {
    skip_if_target_windows!(Ok(()), "uses a POSIX-only command fixture");
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex()
        .with_config(|config| {
            let _ = config.features.enable(Feature::CodeMode);
        })
        .build_with_auto_env(&server)
        .await?;
    let code = r#"
const process = await tools.exec_command({cmd: "for i in 1 2 3 4 5; do sleep 0.2; done; echo nested-done", yield_time_ms: 1});
const polled = await tools.write_stdin({session_id: process.session_id, yield_time_ms: 10000});
text(JSON.stringify(polled));
"#;
    let requests = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("cell"),
                ev_custom_tool_call("cell", "exec", code),
                ev_completed("cell"),
            ]),
            assistant_response("done"),
        ],
    )
    .await;

    submit_unified_exec_turn(&test, "poll inside a cell", PermissionProfile::Disabled).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = requests.requests();
    assert_eq!(requests.len(), 2);
    let output = requests[1].custom_tool_call_output("cell").to_string();
    assert!(output.contains("nested-done"), "{output}");
    assert!(!output.contains("delivered automatically"), "{output}");
    Ok(())
}

fn custom_output(request: &ResponsesRequest, call_id: &str) -> String {
    request
        .custom_tool_call_output_content_and_success(call_id)
        .and_then(|(content, _)| content)
        .unwrap_or_else(|| request.custom_tool_call_output(call_id).to_string())
}

fn assert_wake_delay_refusal(output: &str, expected_kind: &str) {
    assert!(
        output.contains(expected_kind),
        "expected {expected_kind:?} refusal, got: {output}"
    );
    assert!(
        output.contains("continue independent work or end your turn"),
        "expected actionable wake-mode guidance, got: {output}"
    );
    assert!(
        output.contains("native completion event or child report"),
        "expected wake-resume guidance, got: {output}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_mode_root_rejects_idle_sleeps_and_code_mode_timers_and_delivers_real_completion()
-> Result<()> {
    skip_if_target_windows!(Ok(()), "uses a POSIX-only command fixture");
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex()
        .with_config(|config| {
            config
                .features
                .enable(Feature::AsyncProcessCompletion)
                .expect("enable async process completion");
            config
                .features
                .enable(Feature::CodeMode)
                .expect("enable code mode");
            config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Disabled;
        })
        .build_with_auto_env(&server)
        .await?;

    let nested_sleep_code = r#"
try {
  await tools.exec_command({cmd: "sleep 12 && printf 'done\n'", yield_time_ms: 250});
  text("unexpected-success");
} catch (error) {
  text(`caught:${String(error)}`);
}
"#;
    let gated_cmd = "for i in {1..300}; do if test -f async-release; then echo real-completion-tail; exit 0; fi; sleep 0.05; done; exit 9";
    let requests = mount_sse_sequence(
        &server,
        vec![
            tool_response(
                "bare-sleep",
                &json!({ "cmd": "sleep 12", "yield_time_ms": 250 }),
            ),
            tool_response(
                "chained-sleep",
                &json!({ "cmd": "sleep 12 && printf 'done\\n'", "yield_time_ms": 250 }),
            ),
            sse(vec![
                ev_response_created("nested-sleep"),
                ev_custom_tool_call("nested-sleep", "exec", nested_sleep_code),
                ev_completed("nested-sleep"),
            ]),
            sse(vec![
                ev_response_created("timer-bare"),
                ev_custom_tool_call(
                    "timer-bare",
                    "exec",
                    "await new Promise(resolve=>setTimeout(resolve,14000))",
                ),
                ev_completed("timer-bare"),
            ]),
            sse(vec![
                ev_response_created("timer-semi"),
                ev_custom_tool_call(
                    "timer-semi",
                    "exec",
                    "await new Promise(resolve => setTimeout(resolve, 14000));",
                ),
                ev_completed("timer-semi"),
            ]),
            tool_response(
                "literal-sleep",
                &json!({ "cmd": "echo 'sleep 12'", "yield_time_ms": 5000 }),
            ),
            tool_response(
                "real-work",
                &json!({ "cmd": gated_cmd, "yield_time_ms": 250 }),
            ),
            assistant_response("waiting-for-completion"),
            assistant_response("incorporated-completion"),
        ],
    )
    .await;

    let started = std::time::Instant::now();
    submit_unified_exec_turn(
        &test,
        "exercise wake delay guard",
        PermissionProfile::Disabled,
    )
    .await?;

    let mut begun_call_ids = Vec::new();
    wait_for_event(&test.codex, |event| {
        if let EventMsg::ExecCommandBegin(begin) = event {
            begun_call_ids.push(begin.call_id.clone());
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    // None of the rejected sleeps (12s each) or JS timers (14s each) ran.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "rejected delays should return immediately, elapsed={:?}",
        started.elapsed()
    );
    assert!(
        !begun_call_ids.iter().any(|id| {
            matches!(
                id.as_str(),
                "bare-sleep" | "chained-sleep" | "nested-sleep" | "timer-bare" | "timer-semi"
            )
        }),
        "rejected calls must not start any process: {begun_call_ids:?}"
    );
    assert!(
        begun_call_ids.iter().any(|id| id == "literal-sleep"),
        "literal mention command should execute: {begun_call_ids:?}"
    );
    assert!(
        begun_call_ids.iter().any(|id| id == "real-work"),
        "real gated command should execute: {begun_call_ids:?}"
    );

    // Release the real background helper and confirm automatic completion still reaches the owner.
    test.fs()
        .write_file(
            &test.workspace_path_uri("async-release")?,
            Vec::new(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = requests.requests();
    assert_eq!(requests.len(), 9);
    assert_wake_delay_refusal(
        &function_output(&requests[1], "bare-sleep"),
        "Refused idle sleep command in wake mode",
    );
    assert_wake_delay_refusal(
        &function_output(&requests[2], "chained-sleep"),
        "Refused idle sleep command in wake mode",
    );
    let nested_output = custom_output(&requests[3], "nested-sleep");
    assert!(nested_output.contains("caught:"), "{nested_output}");
    assert_wake_delay_refusal(&nested_output, "Refused idle sleep command in wake mode");
    assert_wake_delay_refusal(
        &custom_output(&requests[4], "timer-bare"),
        "Refused standalone timer wait in wake mode",
    );
    assert_wake_delay_refusal(
        &custom_output(&requests[5], "timer-semi"),
        "Refused standalone timer wait in wake mode",
    );
    assert!(
        function_output(&requests[6], "literal-sleep").contains("sleep 12"),
        "literal echo should succeed"
    );
    let completion_inputs = completions(&requests[8].body_json());
    assert_eq!(completion_inputs.len(), 1);
    assert!(
        completion_inputs[0].contains("real-completion-tail"),
        "{completion_inputs:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_mode_child_and_parent_reject_idle_delays_before_real_child_report() -> Result<()> {
    skip_if_target_windows!(Ok(()), "uses a POSIX-only command fixture");
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    use codex_protocol::openai_models::ToolMode;
    use codex_protocol::protocol::SessionSource;
    use core_test_support::responses::ev_function_call_with_namespace;
    use core_test_support::streaming_sse::start_routed_streaming_sse_server;
    use std::sync::Arc;
    use std::sync::Mutex;

    let spawn_args = serde_json::to_string(&json!({
        "message": "child wake delay repro task",
        "task_name": "worker",
    }))?;
    let child_nested_sleep = r#"
try {
  await tools.exec_command({cmd: "sleep 12 && printf 'done\n'", yield_time_ms: 250});
  text("unexpected-child-sleep");
} catch (error) {
  text(`child-caught:${String(error)}`);
}
"#;
    let child_real_work = r#"
const out = await tools.exec_command({cmd: "echo child-real-output", yield_time_ms: 5000});
text(JSON.stringify(out));
"#;

    let (release_child_final, child_final_gate) = tokio::sync::oneshot::channel();
    let root_id = Arc::new(Mutex::new(None::<String>));
    let root_id_for_matcher = Arc::clone(&root_id);
    let (server, _completions) = start_routed_streaming_sse_server(
        vec![
            // Route 0: root thread turns
            vec![
                vec![StreamingSseChunk {
                    gate: None,
                    body: sse(vec![
                        ev_response_created("root-spawn"),
                        ev_function_call_with_namespace(
                            "root-spawn-call",
                            "collaboration",
                            "spawn_agent",
                            &spawn_args,
                        ),
                        ev_completed("root-spawn"),
                    ]),
                }],
                vec![StreamingSseChunk {
                    gate: None,
                    body: sse(vec![
                        ev_response_created("root-timer"),
                        ev_custom_tool_call(
                            "root-timer-call",
                            "exec",
                            "await new Promise(resolve=>setTimeout(resolve,14000))",
                        ),
                        ev_completed("root-timer"),
                    ]),
                }],
                vec![StreamingSseChunk {
                    gate: None,
                    body: sse(vec![
                        ev_response_created("root-yield"),
                        ev_assistant_message("root-yield-msg", "yielding for child report"),
                        ev_completed("root-yield"),
                    ]),
                }],
                vec![StreamingSseChunk {
                    gate: None,
                    body: sse(vec![
                        ev_response_created("root-resumed"),
                        ev_assistant_message("root-final-msg", "incorporated child report"),
                        ev_completed("root-resumed"),
                    ]),
                }],
            ],
            // Route 1: spawned child thread turns
            vec![
                vec![StreamingSseChunk {
                    gate: None,
                    body: sse(vec![
                        ev_response_created("child-sleep"),
                        ev_custom_tool_call("child-sleep-call", "exec", child_nested_sleep),
                        ev_completed("child-sleep"),
                    ]),
                }],
                vec![StreamingSseChunk {
                    gate: None,
                    body: sse(vec![
                        ev_response_created("child-timer"),
                        ev_custom_tool_call(
                            "child-timer-call",
                            "exec",
                            "await new Promise(resolve=>setTimeout(resolve,14000))",
                        ),
                        ev_completed("child-timer"),
                    ]),
                }],
                vec![StreamingSseChunk {
                    gate: None,
                    body: sse(vec![
                        ev_response_created("child-real"),
                        ev_custom_tool_call("child-real-call", "exec", child_real_work),
                        ev_completed("child-real"),
                    ]),
                }],
                vec![StreamingSseChunk {
                    gate: Some(child_final_gate),
                    body: sse(vec![
                        ev_response_created("child-final"),
                        ev_assistant_message("child-final-msg", "child-real-result-marker"),
                        ev_completed("child-final"),
                    ]),
                }],
            ],
        ],
        move |_headers, body| {
            let body: Value = serde_json::from_slice(body).ok()?;
            let thread_id = body["client_metadata"]["thread_id"].as_str()?;
            let text = body.to_string();
            let mut root = root_id_for_matcher
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if root.is_none() && text.contains("spawn wake child and verify guard") {
                *root = Some(thread_id.to_owned());
                return Some(0);
            }
            if root.as_deref() == Some(thread_id) {
                Some(0)
            } else {
                Some(1)
            }
        },
    )
    .await;

    let bootstrap = start_mock_server().await;
    let base_url = format!("{}/v1", server.uri());
    let test = test_codex()
        .with_model("gpt-5.6-sol")
        .with_model_info_override("gpt-5.6-sol", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V2);
            model.tool_mode = Some(ToolMode::CodeMode);
        })
        .with_session_source(SessionSource::Cli)
        .with_config(move |config| {
            for feature in [
                Feature::Collab,
                Feature::MultiAgentV2,
                Feature::CodeMode,
                Feature::AsyncProcessCompletion,
            ] {
                config
                    .features
                    .enable(feature)
                    .expect("test config should allow feature update");
            }
            config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Disabled;
            config.model_provider.base_url = Some(base_url);
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
            config.model_provider.supports_websockets = false;
        })
        .build_with_auto_env(&bootstrap)
        .await?;

    let started = std::time::Instant::now();
    submit_unified_exec_turn(
        &test,
        "spawn wake child and verify guard",
        PermissionProfile::Disabled,
    )
    .await?;

    // Wait for initial root turn completion, then release the child's final report and wait for
    // the root's wake turn incorporating that report.
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    release_child_final
        .send(())
        .expect("release child final response");
    server.wait_for_request_count(8).await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "parent and child idle delays should be refused immediately, elapsed={:?}",
        started.elapsed()
    );

    let all_requests = request_bodies(&server).await;
    let root_thread_id = test.session_configured.thread_id.to_string();
    let root_requests: Vec<&Value> = all_requests
        .iter()
        .filter(|req| req["client_metadata"]["thread_id"].as_str() == Some(root_thread_id.as_str()))
        .collect();
    let child_requests: Vec<&Value> = all_requests
        .iter()
        .filter(|req| req["client_metadata"]["thread_id"].as_str() != Some(root_thread_id.as_str()))
        .collect();

    assert_eq!(root_requests.len(), 4);
    assert_eq!(child_requests.len(), 4);

    let call_output_text = |request: &Value, call_id: &str| -> String {
        request["input"]
            .as_array()
            .expect("request input array")
            .iter()
            .find(|item| {
                matches!(
                    item["type"].as_str(),
                    Some("custom_tool_call_output" | "function_call_output")
                ) && item["call_id"].as_str() == Some(call_id)
            })
            .unwrap_or_else(|| panic!("missing output for {call_id} in {request}"))["output"]
            .to_string()
    };

    let root_after_timer = call_output_text(root_requests[2], "root-timer-call");
    assert_wake_delay_refusal(
        &root_after_timer,
        "Refused standalone timer wait in wake mode",
    );
    assert!(
        !root_after_timer.contains("Wall time:"),
        "{root_after_timer}"
    );
    let root_resumed = root_requests[3]["input"].to_string();
    assert!(
        root_resumed.contains("child-real-result-marker"),
        "parent should wake with child report: {root_resumed}"
    );

    let child_after_sleep = call_output_text(child_requests[1], "child-sleep-call");
    assert!(
        child_after_sleep.contains("child-caught:"),
        "{child_after_sleep}"
    );
    assert!(
        !child_after_sleep.contains("unexpected-child-sleep"),
        "{child_after_sleep}"
    );
    assert!(
        !child_after_sleep.contains("session_id"),
        "{child_after_sleep}"
    );
    assert_wake_delay_refusal(
        &child_after_sleep,
        "Refused idle sleep command in wake mode",
    );
    let child_after_timer = call_output_text(child_requests[2], "child-timer-call");
    assert_wake_delay_refusal(
        &child_after_timer,
        "Refused standalone timer wait in wake mode",
    );
    assert!(
        !child_after_timer.contains("Wall time:"),
        "{child_after_timer}"
    );
    let child_after_real = call_output_text(child_requests[3], "child-real-call");
    assert!(
        child_after_real.contains("child-real-output"),
        "child real work should still succeed: {child_after_real}"
    );

    server.shutdown().await;
    Ok(())
}

#[test_case::test_case("keep_polling_tools")]
#[test_case::test_case("agent_polling_enabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_polling_mode_preserves_sleep_and_code_mode_timers(mode: &str) -> Result<()> {
    skip_if_target_windows!(Ok(()), "uses a POSIX-only command fixture");
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let mode_owned = mode.to_owned();
    let test = test_codex()
        .with_config(move |config| {
            config
                .features
                .enable(Feature::AsyncProcessCompletion)
                .expect("enable async process completion");
            config
                .features
                .enable(Feature::CodeMode)
                .expect("enable code mode");
            match mode_owned.as_str() {
                "keep_polling_tools" => {
                    config.async_completion_polling_tools = codex_features::PollingToolsMode::Keep;
                }
                "agent_polling_enabled" => {
                    config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
                }
                other => panic!("unexpected mode {other}"),
            }
        })
        .build_with_auto_env(&server)
        .await?;

    let requests = mount_sse_sequence(
        &server,
        vec![
            tool_response(
                "poll-sleep",
                &json!({ "cmd": "sleep 0.05 && printf 'poll-ok\\n'", "yield_time_ms": 5000 }),
            ),
            sse(vec![
                ev_response_created("poll-timer"),
                ev_custom_tool_call(
                    "poll-timer",
                    "exec",
                    "await new Promise(resolve => setTimeout(resolve, 10));",
                ),
                ev_completed("poll-timer"),
            ]),
            assistant_response("done"),
        ],
    )
    .await;

    submit_unified_exec_turn(&test, "explicit polling mode", PermissionProfile::Disabled).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = requests.requests();
    assert_eq!(requests.len(), 3);
    let sleep_out = function_output(&requests[1], "poll-sleep");
    assert!(
        sleep_out.contains("poll-ok"),
        "mode={mode}: sleep should run in polling mode: {sleep_out}"
    );
    assert!(!sleep_out.contains("Refused"), "{sleep_out}");
    let timer_out = custom_output(&requests[2], "poll-timer");
    assert!(
        !timer_out.contains("Refused"),
        "mode={mode}: timer should run in polling mode: {timer_out}"
    );
    Ok(())
}
