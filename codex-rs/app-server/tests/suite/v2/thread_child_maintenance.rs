use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::write_models_cache;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SubAgentActivityKind;
use codex_app_server_protocol::ThreadAgentCloseParams;
use codex_app_server_protocol::ThreadAgentCloseResponse;
use codex_app_server_protocol::ThreadCompactStartParams;
use codex_app_server_protocol::ThreadCompactStartResponse;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadRevertParams;
use codex_app_server_protocol::ThreadShakePreviewParams;
use codex_app_server_protocol::ThreadShakePreviewResponse;
use codex_app_server_protocol::ThreadShakeStartParams;
use codex_app_server_protocol::ThreadShakeStartResponse;
use codex_app_server_protocol::ThreadShellCommandParams;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::UserInput as V2UserInput;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const INVALID_REQUEST_ERROR_CODE: i64 = -32600;
const DIRECT_INPUT_ERROR: &str =
    "direct app-server input is not allowed for multi-agent v2 sub-agents";

#[tokio::test]
async fn v2_child_allows_shake_preview_start_and_compact_while_blocking_direct_input() -> Result<()>
{
    const PARENT_PROMPT: &str = "spawn worker for child maintenance rpc test";
    const CHILD_PROMPT: &str = "worker task for maintenance";
    const SPAWN_CALL_ID: &str = "spawn-call-child-maint-rpc";

    let server = responses::start_mock_server().await;
    let spawn_args = serde_json::to_string(&json!({
        "message": CHILD_PROMPT,
        "task_name": "worker",
    }))?;
    let body_contains = |req: &wiremock::Request, needle: &str| {
        std::str::from_utf8(&req.body).is_ok_and(|body| body.contains(needle))
    };

    let _parent_turn = responses::mount_sse_once_match(
        &server,
        move |req: &wiremock::Request| body_contains(req, PARENT_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-parent-1"),
            responses::ev_function_call_with_namespace(
                SPAWN_CALL_ID,
                "collaboration",
                "spawn_agent",
                &spawn_args,
            ),
            responses::ev_completed("resp-parent-1"),
        ]),
    )
    .await;

    let _child_turn = responses::mount_sse_once_match(
        &server,
        |req: &wiremock::Request| {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                return false;
            };
            body["input"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["type"] == "agent_message" && item["recipient"] == "/root/worker"
                })
            })
        },
        responses::sse(vec![
            responses::ev_assistant_message("msg-child-1", "Worker initial answer."),
            responses::ev_completed("resp-child-1"),
        ]),
    )
    .await;

    let _parent_followup = responses::mount_sse_once_match(
        &server,
        move |req: &wiremock::Request| {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                return false;
            };
            body_contains(req, SPAWN_CALL_ID)
                && !body["input"].as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        item["type"] == "agent_message" && item["recipient"] == "/root/worker"
                    })
                })
        },
        responses::sse(vec![
            responses::ev_assistant_message("msg-parent-done", "Parent done."),
            responses::ev_completed("resp-parent-done"),
        ]),
    )
    .await;

    // Fallback mock response for local compaction summarization on the child thread.
    let _compact_summary = responses::mount_sse_once_match(
        &server,
        |req: &wiremock::Request| {
            std::str::from_utf8(&req.body).is_ok_and(|body| body.contains("compact_prompt_marker"))
        },
        responses::sse(vec![
            responses::ev_response_created("resp-compact-1"),
            responses::ev_assistant_message("msg-compact-1", "Compacted child summary."),
            responses::ev_completed("resp-compact-1"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .with_root_config("compact_prompt = \"compact_prompt_marker\"")
        .with_provider_config("supports_websockets = false")
        .with_extra_config(
            "[subagent_context_reduction]\n\
             enabled = true\n\
             threshold_tokens = 120000\n\
             \n\
             [features.multi_agent_v2]\n\
             enabled = true\n\
             agent_polling = \"enabled\"\n\
             typed_reports = false",
        )
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let ThreadStartResponse { thread: parent, .. } = mcp
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;
    let _: TurnStartResponse = mcp
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: parent.id.clone(),
                input: vec![V2UserInput::Text {
                    text: PARENT_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;

    let child_thread_id = timeout(DEFAULT_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                mcp.read_notification("item/completed").await?;
            if let ThreadItemPayload::SubAgentActivity {
                id,
                kind: SubAgentActivityKind::Started,
                agent_thread_id,
                ..
            } = completed.item.payload
                && id == SPAWN_CALL_ID
            {
                return Ok::<String, anyhow::Error>(agent_thread_id);
            }
        }
    })
    .await??;

    for finished_thread in [&parent.id, &child_thread_id] {
        timeout(
            DEFAULT_TIMEOUT,
            mcp.read_stream_until_matching_notification("initial turn completed", |notification| {
                notification.method == "turn/completed"
                    && notification.params.as_ref().is_some_and(|params| {
                        params["threadId"].as_str() == Some(finished_thread.as_str())
                    })
            }),
        )
        .await??;
    }

    // 1. Shake preview succeeds on the loaded V2 child without invoking a model.
    let preview: ThreadShakePreviewResponse = mcp
        .request(|request_id| ClientRequest::ThreadShakePreview {
            request_id,
            params: ThreadShakePreviewParams {
                thread_id: child_thread_id.clone(),
                mode: "elide".to_string(),
            },
        })
        .await?;
    assert!(!preview.preview.fingerprint.is_empty());

    // 2. Shake start succeeds on the loaded V2 child using the preview fingerprint.
    let _: ThreadShakeStartResponse = mcp
        .request(|request_id| ClientRequest::ThreadShakeStart {
            request_id,
            params: ThreadShakeStartParams {
                thread_id: child_thread_id.clone(),
                mode: "elide".to_string(),
                expected_fingerprint: Some(preview.preview.fingerprint),
            },
        })
        .await?;
    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_matching_notification("child shake completed", |notification| {
            notification.method == "turn/completed"
                && notification.params.as_ref().is_some_and(|params| {
                    params["threadId"].as_str() == Some(child_thread_id.as_str())
                })
        }),
    )
    .await??;

    // 3. Compact start succeeds on the loaded V2 child.
    let _: ThreadCompactStartResponse = mcp
        .request(|request_id| ClientRequest::ThreadCompactStart {
            request_id,
            params: ThreadCompactStartParams {
                thread_id: child_thread_id.clone(),
            },
        })
        .await?;
    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_matching_notification("child compact completed", |notification| {
            notification.method == "turn/completed"
                && notification.params.as_ref().is_some_and(|params| {
                    params["threadId"].as_str() == Some(child_thread_id.as_str())
                })
        }),
    )
    .await??;

    // 4. Direct user input, revert, and shell command remain strictly blocked on V2 children.
    let turn_req = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: child_thread_id.clone(),
            input: vec![V2UserInput::Text {
                text: "direct turn".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    let turn_err: JSONRPCError = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(turn_req)),
    )
    .await??;
    assert_eq!(turn_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(turn_err.error.message, DIRECT_INPUT_ERROR);

    let revert_req = mcp
        .send_raw_request(
            "thread/revert",
            Some(serde_json::to_value(ThreadRevertParams {
                thread_id: child_thread_id.clone(),
                before_turn_id: "any-turn".to_string(),
            })?),
        )
        .await?;
    let revert_err: JSONRPCError = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(revert_req)),
    )
    .await??;
    assert_eq!(revert_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(revert_err.error.message, DIRECT_INPUT_ERROR);

    let shell_req = mcp
        .send_raw_request(
            "thread/shellCommand",
            Some(serde_json::to_value(ThreadShellCommandParams {
                thread_id: child_thread_id.clone(),
                command: "echo hi".to_string(),
                timeout_ms: None,
            })?),
        )
        .await?;
    let shell_err: JSONRPCError = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(shell_req)),
    )
    .await??;
    assert_eq!(shell_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(shell_err.error.message, DIRECT_INPUT_ERROR);

    // 5. After closing the child, maintenance RPCs fail explicitly as closed without silently
    // restoring the child.
    let _: ThreadAgentCloseResponse = mcp
        .request(|request_id| ClientRequest::ThreadAgentClose {
            request_id,
            params: ThreadAgentCloseParams {
                thread_id: child_thread_id.clone(),
            },
        })
        .await?;

    for (method, params) in [
        (
            "thread/shake/preview",
            serde_json::to_value(ThreadShakePreviewParams {
                thread_id: child_thread_id.clone(),
                mode: "elide".to_string(),
            })?,
        ),
        (
            "thread/shake/start",
            serde_json::to_value(ThreadShakeStartParams {
                thread_id: child_thread_id.clone(),
                mode: "elide".to_string(),
                expected_fingerprint: None,
            })?,
        ),
        (
            "thread/compact/start",
            serde_json::to_value(ThreadCompactStartParams {
                thread_id: child_thread_id.clone(),
            })?,
        ),
    ] {
        let req = mcp.send_raw_request(method, Some(params)).await?;
        let err: JSONRPCError = timeout(
            DEFAULT_TIMEOUT,
            mcp.read_stream_until_error_message(RequestId::Integer(req)),
        )
        .await??;
        assert_eq!(err.error.code, INVALID_REQUEST_ERROR_CODE);
        assert!(
            err.error.message.contains("closed"),
            "{method} expected closed error, got: {}",
            err.error.message
        );
    }

    Ok(())
}
