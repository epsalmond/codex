//! End-to-end integration tests for issue #80 (`get_context_composition`):
//! - Self, direct descendant, and transitive descendant inspection
//! - Non-descendant (ancestor) and cross-root target refusal
//! - Separation of materialized history composition, Shake sealed prefix, prepared request /
//!   provider usage, and optional prospective Shake savings
//! - Side-effect-free inspection during active, idle, and resumed work

use anyhow::Context;
use anyhow::Result;
use codex_config::config_toml::AgentLifetime;
use codex_core::StartThreadOptions;
use codex_core::config::AgentRoleConfig;
use codex_features::Feature;
use codex_history::InitialHistory;
use codex_history::ResumedHistory;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_thread_store::LoadThreadHistoryParams;
use codex_utils_output_truncation::approx_token_count;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_once_match;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use wiremock::MockServer;

const MAX_CATEGORIES: usize = 12;
const MAX_SERIALIZED_BYTES: usize = 4096;
const MAX_SERIALIZED_TOKENS: usize = 768;

fn json_body(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or_default()
}

fn call_output_text(body: &Value, call_id: &str) -> Option<String> {
    body["input"].as_array()?.iter().find_map(|item| {
        if item["type"] == "function_call_output" && item["call_id"].as_str() == Some(call_id) {
            item["output"].as_str().map(str::to_owned)
        } else {
            None
        }
    })
}

fn has_input_text(body: &Value, needle: &str) -> bool {
    body["input"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            matches!(item["type"].as_str(), Some("message" | "agent_message"))
                && item.to_string().contains(needle)
        })
    })
}

async fn mount(
    server: &MockServer,
    id: &str,
    matcher: impl Fn(&Value) -> bool + Send + Sync + 'static,
    mut events: Vec<Value>,
) {
    events.insert(0, ev_response_created(id));
    if !events
        .iter()
        .any(|event| event["type"] == "response.completed")
    {
        events.push(ev_completed(id));
    }
    mount_response_once_match(
        server,
        move |request: &wiremock::Request| matcher(&json_body(request)),
        sse_response(sse(events)),
    )
    .await;
}

fn multi_agent_builder() -> TestCodexBuilder {
    test_codex()
        .with_model("gpt-5.6-sol")
        .with_model_info_override("gpt-5.6-sol", |model| {
            model.multi_agent_version = Some(codex_protocol::protocol::MultiAgentVersion::V2);
        })
        .with_config(|config| {
            let _ = config.features.enable(Feature::MultiAgentV2);
            config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
            config.multi_agent_v2.max_concurrent_threads_per_session = 8;
            config.agent_max_depth = 3;
            config.agent_roles = BTreeMap::from([(
                "persistent_worker".to_string(),
                AgentRoleConfig {
                    description: Some("Persistent worker".to_string()),
                    config_file: None,
                    nickname_candidates: None,
                    lifetime: Some(AgentLifetime::Persistent),
                    cwd: None,
                },
            )]);
        })
}

fn spawn_call(call_id: &str, task_name: &str, message: &str) -> Value {
    ev_function_call_with_namespace(
        call_id,
        "collaboration",
        "spawn_agent",
        &json!({
            "task_name": task_name,
            "agent_type": "persistent_worker",
            "message": message,
            "fork_turns": "none"
        })
        .to_string(),
    )
}

fn composition_call(call_id: &str, args: Value) -> Value {
    ev_function_call(call_id, "get_context_composition", &args.to_string())
}

fn assert_bounded_composition_json(raw: &str, expected_agent: &str) -> Value {
    assert!(
        raw.len() <= MAX_SERIALIZED_BYTES,
        "snapshot exceeded {MAX_SERIALIZED_BYTES} bytes: {}",
        raw.len()
    );
    assert!(
        approx_token_count(raw) <= MAX_SERIALIZED_TOKENS,
        "snapshot exceeded {MAX_SERIALIZED_TOKENS} tokens: {}",
        approx_token_count(raw)
    );
    let parsed: Value = serde_json::from_str(raw).expect("valid snapshot json");
    assert_eq!(parsed["agent_name"].as_str(), Some(expected_agent));
    assert!(parsed["observed_at"].as_i64().is_some());
    assert_eq!(
        parsed["composition"]["scope"].as_str(),
        Some("materialized_history")
    );
    assert_eq!(
        parsed["composition"]["basis"].as_str(),
        Some("local_estimate")
    );
    let categories = parsed["composition"]["categories"]
        .as_array()
        .expect("categories array");
    assert!(categories.len() <= MAX_CATEGORIES);
    assert_eq!(
        parsed["sealed_prefix"]["scope"].as_str(),
        Some("materialized_history")
    );
    assert_eq!(parsed["sealed_prefix"]["valid"].as_bool(), Some(true));
    parsed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_inspects_self_direct_and_transitive_descendants_and_refuses_non_descendants()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let fixture = multi_agent_builder().build_with_auto_env(&server).await?;

    // Start a separate unrelated root session in the same ThreadManager to test cross-root refusal.
    let foreign = fixture
        .thread_manager
        .start_thread(StartThreadOptions::new(fixture.config.clone()))
        .await?;
    let foreign_id = foreign.thread_id.to_string();

    // Step 1: Root spawns persistent `worker`.
    mount(
        &server,
        "root-1",
        |body| has_input_text(body, "ROOT_START_80") && call_output_text(body, "spawn-w").is_none(),
        vec![spawn_call(
            "spawn-w",
            "worker",
            "WORKER_START_80_SECRET_DO_NOT_LEAK",
        )],
    )
    .await;

    // Step 2: Worker spawns persistent `grandchild` AND attempts forbidden ancestor + cross-root calls.
    let foreign_for_worker = foreign_id.clone();
    mount(
        &server,
        "worker-1",
        |body| {
            has_input_text(body, "WORKER_START_80") && call_output_text(body, "spawn-gc").is_none()
        },
        vec![
            spawn_call("spawn-gc", "grandchild", "GRANDCHILD_START_80"),
            composition_call("w-ancestor", json!({ "target": "/root" })),
            composition_call("w-foreign", json!({ "target": foreign_for_worker })),
        ],
    )
    .await;

    // Step 3: Grandchild completes immediately.
    mount(
        &server,
        "gc-1",
        |body| has_input_text(body, "GRANDCHILD_START_80"),
        vec![
            ev_assistant_message("gc-msg", "grandchild complete"),
            ev_completed_with_tokens("gc-1", 12_345),
        ],
    )
    .await;

    // Step 4: Worker receives tool outputs (recording that ancestor & cross-root were refused) and completes.
    let worker_outputs = Arc::new(tokio::sync::Mutex::new(None::<(String, String)>));
    let worker_outputs_cb = Arc::clone(&worker_outputs);
    mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            let body = json_body(request);
            let ancestor = call_output_text(&body, "w-ancestor");
            let foreign = call_output_text(&body, "w-foreign");
            if let (Some(a), Some(f)) = (ancestor, foreign) {
                if let Ok(mut guard) = worker_outputs_cb.try_lock() {
                    *guard = Some((a, f));
                }
                return true;
            }
            false
        },
        sse_response(sse(vec![
            ev_response_created("worker-2"),
            ev_assistant_message("w-msg", "worker complete"),
            ev_completed_with_tokens("worker-2", 23_456),
        ])),
    )
    .await;

    // Step 5: Root waits briefly via wait_agent or finishes spawn turn, then inspects self, worker,
    // grandchild, cross-root, and unknown-field in a second turn once children are settled.
    mount(
        &server,
        "root-2",
        |body| call_output_text(body, "spawn-w").is_some() && !has_input_text(body, "ROOT_INSPECT"),
        vec![
            ev_assistant_message("r-msg-1", "spawned worker"),
            ev_completed_with_tokens("root-2", 34_567),
        ],
    )
    .await;

    fixture.submit_text_turn("ROOT_START_80").await?;

    // Wait for worker and grandchild turns to finish so both are settled persistent descendants.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let descendants = fixture
            .thread_manager
            .list_spawned_descendants(fixture.session_configured.thread_id)
            .await?;
        let outputs_ready = worker_outputs.lock().await.is_some();
        if outputs_ready
            && descendants.len() == 2
            && descendants.iter().all(|d| {
                matches!(
                    d.live_status,
                    Some(codex_protocol::protocol::AgentStatus::Completed(_))
                )
            })
        {
            break;
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for worker and grandchild to settle (outputs_ready={outputs_ready}, descendants={descendants:?})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (ancestor_err, worker_foreign_err) = worker_outputs
        .lock()
        .await
        .clone()
        .context("worker should have received refusal outputs")?;
    assert!(
        ancestor_err.contains("not this agent or one of its open descendants"),
        "expected ancestor refusal, got: {ancestor_err}"
    );
    assert!(
        worker_foreign_err.contains("not this agent or one of its open descendants"),
        "expected cross-root refusal from worker, got: {worker_foreign_err}"
    );

    // Second root turn: inspect self, direct descendant, transitive descendant, foreign root, and
    // unknown field.
    let foreign_for_root = foreign_id.clone();
    mount(
        &server,
        "root-inspect-1",
        |body| has_input_text(body, "ROOT_INSPECT") && call_output_text(body, "c-self").is_none(),
        vec![
            composition_call("c-self", json!({})),
            composition_call("c-direct", json!({ "target": "worker" })),
            composition_call(
                "c-transitive",
                json!({ "target": "/root/worker/grandchild" }),
            ),
            composition_call("c-foreign", json!({ "target": foreign_for_root })),
            composition_call("c-unknown", json!({ "caller": "/root" })),
        ],
    )
    .await;

    let captured = Arc::new(tokio::sync::Mutex::new(None::<Value>));
    let captured_cb = Arc::clone(&captured);
    mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            let body = json_body(request);
            if call_output_text(&body, "c-self").is_some()
                && call_output_text(&body, "c-direct").is_some()
                && call_output_text(&body, "c-transitive").is_some()
                && call_output_text(&body, "c-foreign").is_some()
                && call_output_text(&body, "c-unknown").is_some()
            {
                if let Ok(mut guard) = captured_cb.try_lock() {
                    *guard = Some(body);
                }
                return true;
            }
            false
        },
        sse_response(sse(vec![
            ev_response_created("root-inspect-2"),
            ev_assistant_message("r-msg-2", "inspected all"),
            ev_completed("root-inspect-2"),
        ])),
    )
    .await;

    fixture.submit_text_turn("ROOT_INSPECT").await?;

    let req = captured
        .lock()
        .await
        .clone()
        .context("expected captured inspection request")?;

    let self_raw = call_output_text(&req, "c-self").context("c-self")?;
    let self_json = assert_bounded_composition_json(&self_raw, "/root");
    assert_eq!(self_json["target_status"].as_str(), Some("loaded_active"));
    assert!(self_json.get("prospective_shake").is_none());

    let direct_raw = call_output_text(&req, "c-direct").context("c-direct")?;
    let direct_json = assert_bounded_composition_json(&direct_raw, "/root/worker");
    assert!(!direct_raw.contains("WORKER_START_80_SECRET_DO_NOT_LEAK"));
    assert_eq!(direct_json["target_status"].as_str(), Some("loaded_idle"));
    assert_eq!(
        direct_json["prepared_request"]["basis"].as_str(),
        Some("usage")
    );
    assert!(
        direct_json["prepared_request"]["provider_usage_at"]
            .as_i64()
            .is_some()
    );

    let transitive_raw = call_output_text(&req, "c-transitive").context("c-transitive")?;
    let transitive_json =
        assert_bounded_composition_json(&transitive_raw, "/root/worker/grandchild");
    assert_eq!(
        transitive_json["target_status"].as_str(),
        Some("loaded_idle")
    );
    assert_eq!(
        transitive_json["prepared_request"]["basis"].as_str(),
        Some("usage")
    );

    let foreign_raw = call_output_text(&req, "c-foreign").context("c-foreign")?;
    assert!(
        foreign_raw.contains("not this agent or one of its open descendants"),
        "expected cross-root refusal, got: {foreign_raw}"
    );

    let unknown_raw = call_output_text(&req, "c-unknown").context("c-unknown")?;
    assert!(
        unknown_raw.contains("unknown field"),
        "expected unknown field refusal, got: {unknown_raw}"
    );

    foreign.thread.shutdown_and_wait().await?;
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prospective_shake_and_resumed_child_inspection_leave_state_and_artifacts_unchanged()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let fixture = multi_agent_builder().build_with_auto_env(&server).await?;

    // Turn 1: seed provider-measured history.
    mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("seed-msg", "seeded"),
            ev_completed_with_tokens("seed-1", 40_000),
        ]),
    )
    .await;
    fixture.submit_text_turn("SEED_PROMPT_80").await?;

    // Inject a large elidable tool output + tail into history so prospective Shake has savings.
    let big_output = "heavy diagnostic output line with padding\n".repeat(1_200);
    let mut extra_items = vec![
        ResponseItem::FunctionCall {
            encrypted_content: None,
            status: None,
            id: None,
            name: "exec_command".to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            encrypted_function_args: None,
            call_id: "elidable-call".to_string(),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some("elidable-call".to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_text(big_output),
            internal_chat_message_metadata_passthrough: None,
        },
    ];
    for idx in 0..32 {
        extra_items.push(ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "assistant".to_string(),
            content: vec![ContentItem::InputText {
                text: format!("tail {idx}: {}", "padding words ".repeat(35)),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        });
    }
    fixture.codex.inject_response_items(extra_items).await?;

    // Shutdown and resume from persisted rollout to verify resumed inspection preserves state.
    let before_resume = fixture
        .codex
        .context_usage_snapshot()
        .await
        .context("captured snapshot before resume")?;
    fixture.codex.shutdown_and_wait().await?;

    let stored = fixture
        .thread_store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: fixture.session_configured.thread_id,
            include_archived: true,
        })
        .await?;
    let resumed = fixture
        .thread_manager
        .resume_thread_with_history(
            fixture.config.clone(),
            InitialHistory::Resumed(ResumedHistory {
                conversation_id: stored.thread_id,
                history: Arc::new(stored.items),
                rollout_path: fixture.session_configured.rollout_path.clone(),
                last_activity_at: None,
                history_revision: None,
            }),
            fixture.thread_manager.auth_manager(),
            /*parent_trace*/ None,
            ClientMcpExtensions::default(),
        )
        .await?;

    // Verify artifacts directory does not exist before inspection.
    let artifacts_dir = fixture
        .home
        .path()
        .join("artifacts")
        .join(stored.thread_id.to_string());
    assert!(!artifacts_dir.exists());

    // Turn 2 on resumed thread: model calls get_context_composition with prospective Shake.
    mount(
        &server,
        "resumed-1",
        |body| {
            has_input_text(body, "INSPECT_SHAKE_80") && call_output_text(body, "c-shake").is_none()
        },
        vec![composition_call(
            "c-shake",
            json!({
                "include_prospective_shake": true,
                "shake_mode": "elide"
            }),
        )],
    )
    .await;

    let captured = Arc::new(tokio::sync::Mutex::new(None::<Value>));
    let captured_cb = Arc::clone(&captured);
    mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            let body = json_body(request);
            if call_output_text(&body, "c-shake").is_some() {
                if let Ok(mut guard) = captured_cb.try_lock() {
                    *guard = Some(body);
                }
                return true;
            }
            false
        },
        sse_response(sse(vec![
            ev_response_created("resumed-2"),
            ev_assistant_message("resumed-msg", "checked shake"),
            ev_completed("resumed-2"),
        ])),
    )
    .await;

    resumed
        .thread
        .start_or_steer_turn(codex_protocol::turn_input::TurnInputRequest::user_input(
            vec![codex_protocol::user_input::UserInput::Text {
                text: "INSPECT_SHAKE_80".to_string(),
                text_elements: Vec::new(),
            }],
        ))
        .await?;
    core_test_support::wait_for_event(&resumed.thread, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let req = captured
        .lock()
        .await
        .clone()
        .context("expected captured shake inspection request")?;
    let raw = call_output_text(&req, "c-shake").context("c-shake output")?;
    let snapshot = assert_bounded_composition_json(&raw, "/root");

    // Sealed prefix and prospective Shake are separate, and prospective Shake reports real savings.
    assert_eq!(
        snapshot["sealed_prefix"]["sealed_item_count"].as_u64(),
        Some(0)
    );
    let shake = &snapshot["prospective_shake"];
    assert_eq!(shake["mode"].as_str(), Some("elide"));
    assert_eq!(shake["watermark"].as_u64(), Some(0));
    assert_eq!(shake["tool_outputs_elidable"].as_u64(), Some(1));
    assert!(
        shake["estimated_removable_tokens"]
            .as_i64()
            .is_some_and(|tokens| tokens > 0)
    );
    assert!(shake.get("unavailable_reason").is_none());

    // Prepared request retains the original provider timestamp from before resume.
    assert_eq!(
        snapshot["prepared_request"]["provider_usage_at"].as_i64(),
        before_resume.provider_usage_at
    );

    // Zero artifacts written on disk!
    assert!(
        !artifacts_dir.exists(),
        "prospective Shake inspection must not create artifacts directory"
    );

    resumed.thread.shutdown_and_wait().await?;
    Ok(())
}

struct DelayedNotifyRespond {
    started: Arc<tokio::sync::Notify>,
    response: wiremock::ResponseTemplate,
}

impl wiremock::Respond for DelayedNotifyRespond {
    fn respond(&self, _request: &wiremock::Request) -> wiremock::ResponseTemplate {
        self.started.notify_one();
        self.response.clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn supervisor_inspects_active_child_during_inflight_turn_without_side_effects() -> Result<()>
{
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let fixture = multi_agent_builder().build_with_auto_env(&server).await?;

    let child_started = Arc::new(tokio::sync::Notify::new());

    // Child's in-flight request uses an async wiremock delay so wiremock stays responsive for the
    // root's inspection turn while the child turn remains actively in-flight.
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(|request: &wiremock::Request| has_input_text(&json_body(request), "ACTIVE_CHILD_80"))
        .respond_with(DelayedNotifyRespond {
            started: Arc::clone(&child_started),
            response: sse_response(sse(vec![
                ev_response_created("active-child-1"),
                ev_assistant_message("active-child-msg", "child finished cleanly"),
                ev_completed_with_tokens("active-child-1", 15_000),
            ]))
            .set_delay(Duration::from_secs(3)),
        })
        .up_to_n_times(1)
        .mount(&server)
        .await;

    // Root turn 1 spawns persistent `active_worker`.
    mount(
        &server,
        "root-active-spawn-1",
        |body| {
            has_input_text(body, "SPAWN_ACTIVE_80") && call_output_text(body, "spawn-aw").is_none()
        },
        vec![spawn_call("spawn-aw", "active_worker", "ACTIVE_CHILD_80")],
    )
    .await;
    mount(
        &server,
        "root-active-spawn-2",
        |body| {
            call_output_text(body, "spawn-aw").is_some()
                && !has_input_text(body, "INSPECT_ACTIVE_80")
        },
        vec![
            ev_assistant_message("r-spawn-done", "spawned active worker"),
            ev_completed("root-active-spawn-2"),
        ],
    )
    .await;

    fixture.submit_text_turn("SPAWN_ACTIVE_80").await?;

    // Wait until the child is actively mid-request.
    tokio::time::timeout(Duration::from_secs(10), child_started.notified())
        .await
        .context("child should reach in-flight sampling request")?;

    // Root turn 2 inspects the actively running child with prospective Shake enabled.
    mount(
        &server,
        "root-active-inspect-1",
        |body| {
            has_input_text(body, "INSPECT_ACTIVE_80")
                && call_output_text(body, "c-active").is_none()
        },
        vec![composition_call(
            "c-active",
            json!({
                "target": "active_worker",
                "include_prospective_shake": true,
                "shake_mode": "elide"
            }),
        )],
    )
    .await;

    let captured = Arc::new(tokio::sync::Mutex::new(None::<Value>));
    let captured_cb = Arc::clone(&captured);
    mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            let body = json_body(request);
            if call_output_text(&body, "c-active").is_some() {
                if let Ok(mut guard) = captured_cb.try_lock() {
                    *guard = Some(body);
                }
                return true;
            }
            false
        },
        sse_response(sse(vec![
            ev_response_created("root-active-inspect-2"),
            ev_assistant_message("r-inspect-done", "inspected active child"),
            ev_completed("root-active-inspect-2"),
        ])),
    )
    .await;

    fixture.submit_text_turn("INSPECT_ACTIVE_80").await?;

    let req = captured
        .lock()
        .await
        .clone()
        .context("expected captured active child inspection request")?;
    let raw = call_output_text(&req, "c-active").context("c-active output")?;
    let snapshot = assert_bounded_composition_json(&raw, "/root/active_worker");
    assert_eq!(snapshot["target_status"].as_str(), Some("loaded_active"));
    assert_eq!(
        snapshot["prospective_shake"]["mode"].as_str(),
        Some("elide")
    );
    assert_eq!(snapshot["prospective_shake"]["watermark"].as_u64(), Some(0));

    // Wait for the delayed child response to arrive and verify it completes cleanly without corruption.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let descendants = fixture
            .thread_manager
            .list_spawned_descendants(fixture.session_configured.thread_id)
            .await?;
        if descendants.len() == 1
            && matches!(
                descendants[0].live_status,
                Some(codex_protocol::protocol::AgentStatus::Completed(_))
            )
        {
            let child_thread = fixture
                .thread_manager
                .get_thread(descendants[0].thread_id)
                .await?;
            let child_usage = child_thread
                .context_usage_snapshot()
                .await
                .context("child should have captured usage after completing")?;
            assert_eq!(
                child_usage.basis,
                codex_protocol::context_usage::ContextTokenBasis::Usage
            );
            assert!(child_usage.provider_usage_at.is_some());
            break;
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for active child to complete cleanly"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}
