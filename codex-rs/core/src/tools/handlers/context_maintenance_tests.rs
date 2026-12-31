use super::*;
use crate::CodexThread;
use crate::StartThreadOptions;
use crate::ThreadManager;
use crate::agent::api::AgentInput;
use crate::agent::api::SpawnRequest;
use crate::agent::types::AgentMessage;
use crate::agent::types::ContextReductionOutcome;
use crate::agent::types::MessageDeliveryMode;
use crate::agent::types::SpawnAgentOptions;
use crate::config::Config;
use crate::config::ConfigBuilder;
use crate::init_state_db;
use crate::session::TurnInput;
use crate::session::explicit_maintenance::ExplicitMaintenanceResult;
use crate::session::explicit_maintenance::ExplicitMaintenanceStatus;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::state::TaskKind;
use crate::tasks::SessionTask;
use crate::tasks::SessionTaskResult;
use crate::tools::handlers::context_settings::MAX_MODEL_OUTPUT_BYTES;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_features::AgentPolling;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

struct HeldTestTask {
    finish: Arc<Notify>,
}

impl SessionTask for HeldTestTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }

    fn span_name(&self) -> &'static str {
        "session_task.context_maintenance_test"
    }

    async fn run(
        self: Arc<Self>,
        _session: Arc<Session>,
        _ctx: Arc<crate::session::turn_context::TurnContext>,
        _input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> SessionTaskResult {
        tokio::select! {
            _ = self.finish.notified() => {}
            _ = cancellation_token.cancelled() => {}
        }
        Ok(None)
    }
}

fn invocation(
    session: Arc<Session>,
    step_context: Arc<StepContext>,
    tool_name: &str,
    arguments: Value,
) -> ToolInvocation {
    ToolInvocation {
        session,
        step_context,
        cancellation_token: CancellationToken::new(),
        tracker: Arc::new(Mutex::new(TurnDiffTracker::default())),
        call_id: "call-maint-1".into(),
        tool_name: ToolName::plain(tool_name),
        source: crate::tools::context::ToolCallSource::Direct,
        native_call: None,
        environments: Default::default(),
        payload: ToolPayload::Function {
            arguments: arguments.to_string(),
        },
    }
}

async fn install_active_turn(
    session: &Arc<Session>,
    turn: Arc<crate::session::turn_context::TurnContext>,
) -> Arc<Notify> {
    let finish = Arc::new(Notify::new());
    session
        .spawn_task(
            turn,
            Vec::new(),
            HeldTestTask {
                finish: Arc::clone(&finish),
            },
        )
        .await;
    finish
}

async fn wait_until_idle(thread: &Arc<CodexThread>) {
    timeout(Duration::from_secs(10), async {
        loop {
            if thread.session.active_turn.lock().await.is_none()
                && crate::agent::status::is_final(&thread.agent_status().await)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("thread should become idle");
}

async fn seed_elidable_history(thread: &Arc<CodexThread>) {
    let large_output = format!("MARKER_LARGE_TOOL_OUTPUT {}", "x".repeat(24_000));
    let tail_text = format!("RECENT_TAIL {}", "y".repeat(20_000));
    let items: Vec<ResponseItem> = serde_json::from_value(json!([
        {
            "type": "function_call",
            "id": "call-big-1",
            "call_id": "call-big-1",
            "name": "shell",
            "arguments": "{\"cmd\":\"cat big.log\"}"
        },
        {
            "type": "function_call_output",
            "call_id": "call-big-1",
            "output": large_output
        },
        {
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": tail_text}]
        }
    ]))
    .expect("valid history items");
    thread
        .inject_response_items(items)
        .await
        .expect("inject elidable history");
}

async fn wait_for_queue_only_maintenance_result(
    parent: &Arc<CodexThread>,
    expected_request_id: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let (items, _, _) = parent.session.input_queue.preview_deliverable_mail().await;
            for item in items {
                if let TurnInput::InterAgentCommunication(comm) = item {
                    assert!(
                        !comm.trigger_turn,
                        "maintenance completion must use queue-only delivery (trigger_turn=false)"
                    );
                    if let Some(start) = comm
                        .content
                        .find("{\"kind\":\"context_maintenance_result\"")
                        && let Some(end) = comm.content[start..].rfind('}')
                    {
                        let json_slice = &comm.content[start..=start + end];
                        if let Ok(parsed) = serde_json::from_str::<Value>(json_slice)
                            && parsed["request_id"].as_str() == Some(expected_request_id)
                        {
                            return parsed;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("parent should receive correlated queue-only maintenance result")
}

async fn setup_multi_agent_fixture() -> (
    wiremock::MockServer,
    TempDir,
    Config,
    ThreadManager,
    Arc<CodexThread>,
    Arc<CodexThread>,
) {
    let server = responses::start_mock_server().await;
    let home = TempDir::new().expect("tempdir");
    let mut config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .build()
        .await
        .expect("config");
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("enable multi-agent v2");
    config.multi_agent_v2.agent_polling = AgentPolling::Enabled;
    config.multi_agent_v2.typed_reports = false;
    config.multi_agent_v2.max_concurrent_threads_per_session = 8;
    config.agent_max_depth = 3;
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    config.subagent_context_reduction.enabled = true;
    config.subagent_context_reduction.threshold_tokens = 120_000;

    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let is_remote_compact = serde_json::from_slice::<Value>(&req.body)
                .ok()
                .and_then(|body| body["input"].as_array().cloned())
                .is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item["type"] == "compaction_trigger")
                });
            if is_remote_compact {
                responses::sse_response(responses::sse(vec![
                    responses::ev_response_created("resp-compact"),
                    json!({
                        "type": "response.output_item.done",
                        "item": {"type": "compaction", "encrypted_content": "COMPACTED_SUMMARY"}
                    }),
                    responses::ev_completed("resp-compact"),
                ]))
            } else {
                responses::sse_response(responses::sse(vec![
                    responses::ev_response_created("resp-ready"),
                    responses::ev_assistant_message("msg-ready", "ready"),
                    responses::ev_completed("resp-ready"),
                ]))
            }
        })
        .mount(&server)
        .await;

    let state_db = init_state_db(&config).await;
    let manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        state_db,
    );

    let root_a = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root A")
        .thread;
    let root_b = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root B")
        .thread;
    (server, home, config, manager, root_a, root_b)
}

async fn spawn_child(
    parent: &Arc<CodexThread>,
    config: &Config,
    name: &str,
    depth: i32,
) -> Arc<CodexThread> {
    let parent_path = parent
        .session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root);
    let child_path = parent_path.join(name).expect("child path");
    let source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: parent.session.thread_id,
        depth,
        agent_path: Some(child_path),
        agent_nickname: None,
        agent_role: None,
    });
    let (live, _) = parent
        .session
        .services
        .agent_control
        .spawn(SpawnRequest {
            caller: parent.session.thread_id,
            config: config.clone(),
            input: AgentInput::Message {
                message: AgentMessage::Plaintext("work".to_string()),
                mode: MessageDeliveryMode::TriggerTurn,
                source_tool_call_id: None,
                source_response_id: None,
            },
            source,
            options: SpawnAgentOptions {
                lifetime: Some(codex_config::config_toml::AgentLifetime::Persistent),
                ..Default::default()
            },
        })
        .await
        .expect("spawn child");
    parent
        .session
        .services
        .local_agent_runtime
        .upgrade()
        .expect("state")
        .get_thread(live.thread_id)
        .await
        .expect("loaded child")
}

#[tokio::test]
async fn parent_maintenance_tools_enforce_ancestry_and_deliver_queue_only_idle_results() {
    let (server, _home, config, _manager, root_a, root_b) = setup_multi_agent_fixture().await;
    let worker = spawn_child(&root_a, &config, "worker", 1).await;
    let worker_2 = spawn_child(&root_a, &config, "worker_2", 1).await;
    let sub = spawn_child(&worker, &config, "sub", 2).await;
    let foreign_child = spawn_child(&root_b, &config, "worker", 1).await;

    for child in [&worker, &worker_2, &sub, &foreign_child] {
        wait_until_idle(child).await;
    }

    seed_elidable_history(&worker).await;
    seed_elidable_history(&sub).await;

    let root_a_step = StepContext::for_test(root_a.session.new_default_turn().await);
    let worker_step = StepContext::for_test(worker.session.new_default_turn().await);
    let sub_step = StepContext::for_test(sub.session.new_default_turn().await);

    // 1. Unauthorized targets (self, sibling, prefix-collision sibling, ancestor, foreign) fail.
    for (caller, step, target) in [
        (&root_a, &root_a_step, "/root".to_string()),
        (&worker, &worker_step, "/root".to_string()),
        (&worker, &worker_step, "/root/worker".to_string()),
        (&worker, &worker_step, "/root/worker_2".to_string()),
        (&sub, &sub_step, "/root/worker".to_string()),
        (
            &root_a,
            &root_a_step,
            foreign_child.session.thread_id.to_string(),
        ),
    ] {
        let err = ShakeAgentHandler
            .handle(invocation(
                Arc::clone(&caller.session),
                Arc::clone(step),
                SHAKE_AGENT_TOOL_NAME,
                json!({"target": target}),
            ))
            .await
            .err()
            .expect("unauthorized shake_agent must fail");
        assert!(err.to_string().len() <= MAX_MODEL_OUTPUT_BYTES);

        let err = CompactAgentHandler
            .handle(invocation(
                Arc::clone(&caller.session),
                Arc::clone(step),
                COMPACT_AGENT_TOOL_NAME,
                json!({"target": target}),
            ))
            .await
            .err()
            .expect("unauthorized compact_agent must fail");
        assert!(err.to_string().len() <= MAX_MODEL_OUTPUT_BYTES);
    }

    // 2. Read-only preview on a loaded descendant runs with zero model requests and no disk writes.
    let requests_before = server.received_requests().await.expect("requests").len();
    let preview_out = ShakeAgentHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            SHAKE_AGENT_TOOL_NAME,
            json!({"target": "/root/worker", "mode": "elide", "preview": true}),
        ))
        .await
        .expect("preview should succeed");
    let preview: Value = serde_json::from_str(&preview_out.log_output()).expect("valid json");
    assert_eq!(preview["preview"], json!(true));
    assert_eq!(preview["target"], json!("/root/worker"));
    assert_eq!(preview["tool_outputs"], json!(1));
    let fingerprint = preview["fingerprint"]
        .as_str()
        .expect("fingerprint string")
        .to_string();
    assert_eq!(
        server.received_requests().await.expect("requests").len(),
        requests_before,
        "preview must not invoke a model"
    );

    // 3. Stale fingerprint refusal executes truthfully without fabricating tokens_after.
    let stale_out = ShakeAgentHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            SHAKE_AGENT_TOOL_NAME,
            json!({
                "target": "/root/worker",
                "mode": "elide",
                "expected_fingerprint": "0000000000000000000000000000000000000000",
            }),
        ))
        .await
        .expect("stale shake acceptance should succeed synchronously");
    let stale_receipt: Value = serde_json::from_str(&stale_out.log_output()).expect("valid json");
    assert_eq!(stale_receipt["accepted"], json!(true));
    assert_eq!(stale_receipt["state"], json!("admitted_idle"));
    let stale_req_id = stale_receipt["request_id"].as_str().expect("request_id");
    let stale_result = wait_for_queue_only_maintenance_result(&root_a, stale_req_id).await;
    assert_eq!(stale_result["status"], json!("stale"));
    assert_eq!(stale_result["tokens_after"], Value::Null);
    wait_until_idle(&worker).await;

    // 4. Matching fingerprint applies manual shake below auto threshold and delivers correlated
    // queue-only completion without waking root_a into an implicit turn.
    let apply_out = ShakeAgentHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            SHAKE_AGENT_TOOL_NAME,
            json!({
                "target": "/root/worker",
                "mode": "elide",
                "expected_fingerprint": fingerprint,
            }),
        ))
        .await
        .expect("shake_agent should accept");
    let apply_receipt: Value = serde_json::from_str(&apply_out.log_output()).expect("valid json");
    assert_eq!(apply_receipt["accepted"], json!(true));
    let apply_req_id = apply_receipt["request_id"].as_str().expect("request_id");
    let apply_result = wait_for_queue_only_maintenance_result(&root_a, apply_req_id).await;
    assert_eq!(apply_result["status"], json!("applied"));
    assert_eq!(apply_result["operation"], json!("shake"));
    assert_eq!(apply_result["mode"], json!("elide"));
    assert!(
        apply_result["tokens_after"].as_i64().is_some(),
        "applied shake must report measured post-size"
    );
    assert!(
        root_a.session.active_turn.lock().await.is_none(),
        "queue-only delivery must not start an implicit turn on the parent"
    );
    let last_reduction = worker
        .session
        .last_context_reduction_for_test()
        .await
        .expect("reduction recorded");
    assert_eq!(last_reduction.outcome, ContextReductionOutcome::Shaken);
    wait_until_idle(&worker).await;

    // 5. Transitive descendant (`worker/sub`) also succeeds via parent tool.
    let sub_out = ShakeAgentHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            SHAKE_AGENT_TOOL_NAME,
            json!({"target": "worker/sub", "mode": "elide"}),
        ))
        .await
        .expect("transitive descendant shake should accept");
    let sub_receipt: Value = serde_json::from_str(&sub_out.log_output()).expect("valid json");
    let sub_req_id = sub_receipt["request_id"].as_str().expect("request_id");
    let sub_result = wait_for_queue_only_maintenance_result(&root_a, sub_req_id).await;
    assert_eq!(sub_result["target"], json!("/root/worker/sub"));
    assert_eq!(sub_result["status"], json!("applied"));
    wait_until_idle(&sub).await;

    // 6. Idle compact_agent succeeds through the shared inline compactor and reports applied.
    let compact_out = CompactAgentHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            COMPACT_AGENT_TOOL_NAME,
            json!({"target": "/root/worker"}),
        ))
        .await
        .expect("compact_agent should accept");
    let compact_receipt: Value =
        serde_json::from_str(&compact_out.log_output()).expect("valid json");
    assert_eq!(compact_receipt["operation"], json!("compact"));
    assert_eq!(compact_receipt["state"], json!("admitted_idle"));
    let compact_req_id = compact_receipt["request_id"].as_str().expect("request_id");
    let compact_result = wait_for_queue_only_maintenance_result(&root_a, compact_req_id).await;
    assert_eq!(
        compact_result["status"],
        json!("applied"),
        "unexpected compact_result: {compact_result}"
    );
    assert_eq!(compact_result["operation"], json!("compact"));
    wait_until_idle(&worker).await;
}

#[tokio::test]
async fn active_child_queues_rejects_duplicates_hands_off_on_finish_and_cancels_on_abort() {
    let (_server, _home, config, _manager, root_a, _root_b) = setup_multi_agent_fixture().await;
    let worker = spawn_child(&root_a, &config, "worker", 1).await;
    wait_until_idle(&worker).await;
    seed_elidable_history(&worker).await;

    // 1. Install an active Regular turn on the child (simulating a running provider/tool call).
    let turn = worker.session.new_default_turn().await;
    let finish = install_active_turn(&worker.session, Arc::clone(&turn)).await;

    // Active preview succeeds without writing artifacts or blocking the running turn.
    let active_preview = worker
        .preview_shake(ShakeMode::Elide)
        .await
        .expect("active child preview_shake should succeed");
    assert_eq!(active_preview.tool_outputs, 1);

    // Queue explicit Shake bound to the active turn.
    let (tx1, rx1) = oneshot::channel::<ExplicitMaintenanceResult>();
    let receipt = worker
        .session
        .request_explicit_maintenance(
            "req-active-1".to_string(),
            ExplicitMaintenanceOp::Shake {
                mode: ShakeMode::Elide,
                expected_fingerprint: Some(active_preview.fingerprint),
            },
            /*parent*/ None,
            Some(tx1),
        )
        .await
        .expect("active queue should succeed");
    assert_eq!(
        receipt.acceptance,
        ExplicitMaintenanceAcceptance::QueuedForActiveTurn
    );

    // Bounded capacity = 1: a duplicate request while one is pending is rejected cleanly.
    let dup_err = worker
        .session
        .request_explicit_maintenance(
            "req-active-dup".to_string(),
            ExplicitMaintenanceOp::Compact,
            /*parent*/ None,
            /*result_tx*/ None,
        )
        .await
        .expect_err("duplicate maintenance while pending must be rejected");
    assert!(dup_err.to_string().contains("already pending"), "{dup_err}");

    // When the active turn finishes without another sample, on_task_finished atomically hands
    // off the bound request into an isolated idle maintenance task and executes it.
    finish.notify_one();
    let result = timeout(Duration::from_secs(10), rx1)
        .await
        .expect("maintenance result timeout")
        .expect("result channel");
    assert_eq!(result.request_id, "req-active-1");
    assert_eq!(result.status, ExplicitMaintenanceStatus::Applied);
    assert!(result.tokens_after.is_some());
    wait_until_idle(&worker).await;

    // 2. Aborting an active turn with a pending request resolves truthfully as Cancelled
    // with tokens_after = None and never silently targets a future turn.
    let turn2 = worker.session.new_default_turn().await;
    let _finish2 = install_active_turn(&worker.session, Arc::clone(&turn2)).await;
    let (tx2, rx2) = oneshot::channel::<ExplicitMaintenanceResult>();
    worker
        .session
        .request_explicit_maintenance(
            "req-active-cancel".to_string(),
            ExplicitMaintenanceOp::Compact,
            /*parent*/ None,
            Some(tx2),
        )
        .await
        .expect("queue second request");
    worker
        .session
        .abort_all_tasks(codex_protocol::protocol::TurnAbortReason::Interrupted)
        .await;
    let cancelled = timeout(Duration::from_secs(10), rx2)
        .await
        .expect("cancel result timeout")
        .expect("cancel result channel");
    assert_eq!(cancelled.request_id, "req-active-cancel");
    assert_eq!(cancelled.status, ExplicitMaintenanceStatus::Cancelled);
    assert_eq!(cancelled.tokens_after, None);
    assert!(
        worker.session.active_turn.lock().await.is_none(),
        "aborted turn should release active_turn slot"
    );
}
