use super::*;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::state::TaskKind;
use crate::tasks::SessionTask;
use crate::tasks::SessionTaskResult;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_protocol::context_usage::ContextTokenBasis;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct HeldTestTask {
    finish: Arc<Notify>,
}

impl SessionTask for HeldTestTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }

    fn span_name(&self) -> &'static str {
        "session_task.context_settings_test"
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
        call_id: "call-1".into(),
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

#[tokio::test]
async fn self_read_update_reset_tracks_pending_revision_and_preserves_usage_snapshot() {
    let (session, _) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn = session.new_default_turn().await;
    let finish = install_active_turn(&session, Arc::clone(&turn)).await;
    let step = StepContext::for_test(Arc::clone(&turn));
    let captured_revision = step.settings.context_settings_revision;

    // Missing observation remains null and is never synthesized by reading settings.
    let read_out = GetContextSettingsHandler
        .handle(invocation(
            Arc::clone(&session),
            Arc::clone(&step),
            GET_CONTEXT_SETTINGS_TOOL_NAME,
            json!({}),
        ))
        .await
        .expect("read should succeed");
    let rendered = read_out.log_output();
    assert!(rendered.len() <= MAX_MODEL_OUTPUT_BYTES);
    assert!(approx_token_count(&rendered) <= MAX_MODEL_OUTPUT_TOKENS);
    let parsed: Value = serde_json::from_str(&rendered).expect("valid json");
    assert_eq!(parsed["applies_at"], json!("next_uncaptured_request"));
    assert_eq!(parsed["usage"], Value::Null);
    assert_eq!(
        parsed["snapshot"]["captured_revision"],
        json!(captured_revision)
    );
    assert_eq!(
        parsed["snapshot"]["published_revision"],
        json!(captured_revision)
    );
    assert_eq!(parsed["snapshot"]["pending_next_request"], json!(false));
    assert_eq!(session.context_usage_snapshot().await, None);

    // Seed an existing captured usage snapshot with fixed timestamps; reads/writes must leave it untouched.
    let existing_usage = AgentContextUsage {
        active_tokens: 42_000,
        prepared_request_tokens: Some(42_000),
        basis: ContextTokenBasis::Usage,
        last_reduction: None,
        selected_model: Some("earlier-model".to_string()),
        child_policy_enabled: None,
        child_active_cap_tokens: None,
        model_window_tokens: Some(200_000),
        observed_at: Some(1_700_000_010),
        provider_usage_at: Some(1_700_000_000),
        shake_watermark: Some(7),
    };
    session
        .set_context_usage_snapshot_for_test(Some(existing_usage.clone()))
        .await;

    let before_step_settings = Arc::clone(&step.settings);
    let update_out = UpdateContextSettingsHandler
        .handle(invocation(
            Arc::clone(&session),
            Arc::clone(&step),
            UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
            json!({
                "shake_threshold": {"type": "percent", "percent": 55},
                "shake_cold_resume": false,
                "shake_min_elidable_percent": 15,
                "shake_min_savings_tokens": 500,
                "compaction_threshold": {"type": "tokens", "tokens": 60000},
                "compaction_scope": "body_after_prefix",
                "post_turn_compaction_percent": 75,
                "child_reduction_enabled": false,
                "child_reduction_threshold_tokens": 120000
            }),
        ))
        .await
        .expect("patch should succeed");
    let update_text = update_out.log_output();
    assert!(update_text.len() <= MAX_MODEL_OUTPUT_BYTES);
    assert!(approx_token_count(&update_text) <= MAX_MODEL_OUTPUT_TOKENS);
    let updated: Value = serde_json::from_str(&update_text).expect("valid json");
    assert_eq!(updated["applies_at"], json!("next_uncaptured_request"));
    assert_eq!(
        updated["snapshot"]["captured_revision"],
        json!(captured_revision)
    );
    assert_eq!(
        updated["snapshot"]["published_revision"],
        json!(captured_revision + 1)
    );
    assert_eq!(updated["snapshot"]["pending_next_request"], json!(true));
    assert_eq!(
        updated["policy"]["effective"]["shake_threshold"],
        json!({"type": "percent", "percent": 55})
    );
    assert_eq!(
        updated["policy"]["effective"]["compaction_scope"],
        json!("body_after_prefix")
    );
    assert_eq!(
        updated["policy"]["effective"]["post_turn_compaction_percent"],
        json!(75)
    );
    assert_eq!(updated["usage"]["observed_at"], json!(1_700_000_010));
    assert_eq!(updated["usage"]["selected_model"], json!("earlier-model"));
    assert_eq!(updated["usage"].get("prepared_request_tokens"), None);
    assert!(
        updated["usage"]
            .get("shake_watermark")
            .is_none_or(Value::is_null)
    );
    assert_eq!(
        session.context_usage_snapshot().await,
        Some(existing_usage.clone())
    );
    // In-flight step retains its immutable captured settings; next_step_settings advances.
    assert!(Arc::ptr_eq(&step.settings, &before_step_settings));
    let next_published = turn.current_step_settings();
    assert_eq!(
        next_published.context_settings_revision,
        captured_revision + 1
    );
    assert_eq!(
        next_published
            .context_settings
            .as_ref()
            .expect("resolved view")
            .effective
            .post_turn_compaction_percent,
        75
    );

    // Reset restores baseline without affecting usage snapshot or in-flight step.
    let reset_out = UpdateContextSettingsHandler
        .handle(invocation(
            Arc::clone(&session),
            Arc::clone(&step),
            UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
            json!({"reset": true}),
        ))
        .await
        .expect("reset should succeed");
    let reset_json: Value = serde_json::from_str(&reset_out.log_output()).expect("valid json");
    assert_eq!(
        reset_json["snapshot"]["published_revision"],
        json!(captured_revision + 2)
    );
    assert_eq!(
        reset_json["policy"]["requested"],
        serde_json::to_value(ContextSettingsOverrides::default()).expect("default json")
    );
    assert_eq!(session.context_usage_snapshot().await, Some(existing_usage));
    assert!(Arc::ptr_eq(&step.settings, &before_step_settings));
    finish.notify_waiters();
}

#[tokio::test]
async fn self_tools_reject_unknown_null_conflicting_and_out_of_range_without_partial_writes() {
    let (session, turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let finish = install_active_turn(&session, Arc::clone(&turn)).await;
    let step = StepContext::for_test(Arc::clone(&turn));

    // Seed one valid setting so we can verify rejected updates never partially mutate it.
    UpdateContextSettingsHandler
        .handle(invocation(
            Arc::clone(&session),
            Arc::clone(&step),
            UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
            json!({"post_turn_compaction_percent": 40}),
        ))
        .await
        .expect("seed patch");
    let before_snapshot = session.context_settings_snapshot().await;
    let before_next = turn.current_step_settings();

    // Unknown field, explicit null target, empty target, and missing target on read are rejected.
    for invalid_read in [
        json!({"unknown_field": 1}),
        json!({"target": null}),
        json!({"target": ""}),
        json!({"target": "   "}),
        json!({"target": "/root/child"}),
    ] {
        let read_err = GetContextSettingsHandler
            .handle(invocation(
                Arc::clone(&session),
                Arc::clone(&step),
                GET_CONTEXT_SETTINGS_TOOL_NAME,
                invalid_read.clone(),
            ))
            .await
            .err()
            .unwrap_or_else(|| panic!("invalid read payload must fail: {invalid_read}"));
        assert!(matches!(read_err, FunctionCallError::RespondToModel(_)));
    }

    let invalid_payloads = vec![
        json!({}),
        json!({"target": null, "reset": true}),
        json!({"target": "", "reset": true}),
        json!({"target": "   ", "reset": true}),
        json!({"target": "/root/child"}),
        json!({"reset": false}),
        json!({"reset": true, "shake_cold_resume": false}),
        json!({"unknown_field": 1}),
        json!({"max_threshold_tokens": 50000}),
        json!({"cache_ttl": "5m"}),
        json!({"shake_cold_resume": null}),
        json!({"compaction_threshold": {"type": "off"}}),
        json!({"shake_threshold": {"type": "off", "extra": 1}}),
        json!({"shake_cold_resume": false, "shake_threshold": {"type": "off", "extra": 1}}),
        json!({"shake_threshold": {"type": "percent", "percent": 50, "extra": 1}}),
        json!({"compaction_threshold": {"type": "modelDefault", "extra": 1}}),
        json!({"shake_cold_resume": false, "compaction_threshold": {"type": "modelDefault", "extra": 1}}),
        json!({"compaction_threshold": {"type": "tokens", "tokens": 50000, "extra": 1}}),
        // Multi-field payload where one field is valid and another is invalid must commit neither.
        json!({
            "shake_cold_resume": false,
            "shake_threshold": {"type": "percent", "percent": 0}
        }),
        json!({
            "shake_cold_resume": false,
            "shake_threshold": {"type": "percent", "percent": 101}
        }),
        json!({
            "shake_cold_resume": false,
            "shake_threshold": {"type": "tokens", "tokens": 0}
        }),
        json!({
            "shake_cold_resume": false,
            "compaction_threshold": {"type": "tokens", "tokens": 0}
        }),
        json!({
            "shake_cold_resume": false,
            "shake_min_elidable_percent": 101
        }),
        json!({
            "shake_cold_resume": false,
            "shake_min_savings_tokens": -1
        }),
        json!({
            "shake_cold_resume": false,
            "post_turn_compaction_percent": 101
        }),
        json!({
            "shake_cold_resume": false,
            "child_reduction_threshold_tokens": 0
        }),
    ];

    for payload in invalid_payloads {
        let err = UpdateContextSettingsHandler
            .handle(invocation(
                Arc::clone(&session),
                Arc::clone(&step),
                UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
                payload.clone(),
            ))
            .await
            .err()
            .unwrap_or_else(|| panic!("expected rejection for {payload}"));
        let FunctionCallError::RespondToModel(message) = err else {
            panic!("expected RespondToModel error for {payload}, got {err:?}");
        };
        assert!(message.len() <= MAX_MODEL_OUTPUT_BYTES);
        assert!(approx_token_count(&message) <= MAX_MODEL_OUTPUT_TOKENS);
        assert_eq!(
            session.context_settings_snapshot().await,
            before_snapshot,
            "no partial write allowed for {payload}"
        );
        assert!(Arc::ptr_eq(&turn.current_step_settings(), &before_next));
    }
    finish.notify_waiters();
}

#[test]
fn bound_model_text_enforces_byte_and_token_limits_on_multibyte_input() {
    let huge_ascii = "x".repeat(10_000);
    let bounded_ascii = bound_model_text(huge_ascii);
    assert!(bounded_ascii.len() <= MAX_MODEL_OUTPUT_BYTES);
    assert!(approx_token_count(&bounded_ascii) <= MAX_MODEL_OUTPUT_TOKENS);
    assert!(bounded_ascii.ends_with("...[truncated]"));

    let huge_utf8 = "🚀".repeat(2_000);
    let bounded_utf8 = bound_model_text(huge_utf8);
    assert!(bounded_utf8.len() <= MAX_MODEL_OUTPUT_BYTES);
    assert!(approx_token_count(&bounded_utf8) <= MAX_MODEL_OUTPUT_TOKENS);
    assert!(bounded_utf8.ends_with("...[truncated]"));
}

#[tokio::test]
async fn parent_tools_inspect_tune_and_reset_descendants_and_reject_unauthorized_targets() {
    use crate::CodexThread;
    use crate::ThreadManager;
    use crate::agent::api::AgentInput;
    use crate::agent::api::SpawnRequest;
    use crate::agent::types::AgentMessage;
    use crate::agent::types::MessageDeliveryMode;
    use crate::agent::types::SpawnAgentOptions;
    use crate::config::Config;
    use crate::config::ConfigBuilder;
    use crate::init_state_db;
    use crate::thread_manager::StartThreadOptions;
    use codex_features::AgentPolling;
    use codex_features::Feature;
    use codex_login::CodexAuth;
    use codex_protocol::AgentPath;
    use codex_protocol::ThreadId;
    use codex_protocol::protocol::SessionSource;
    use codex_protocol::protocol::SubAgentSource;
    use core_test_support::responses;
    use tempfile::TempDir;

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
        .respond_with(responses::sse_response(responses::sse(vec![
            responses::ev_response_created("resp-ready"),
            responses::ev_assistant_message("msg-ready", "ready"),
            responses::ev_completed("resp-ready"),
        ])))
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

    let worker = spawn_child(&root_a, &config, "worker", 1).await;
    let worker_2 = spawn_child(&root_a, &config, "worker_2", 1).await;
    let sub = spawn_child(&worker, &config, "sub", 2).await;
    let cousin = spawn_child(&worker_2, &config, "cousin", 2).await;
    let foreign_child = spawn_child(&root_b, &config, "worker", 1).await;

    // Wait until every initial spawn turn finishes before recording the HTTP request baseline,
    // so the post-test check proves context-settings tools launch zero model requests.
    for child in [&worker, &worker_2, &sub, &cousin, &foreign_child] {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if crate::agent::status::is_final(&child.agent_status().await) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("initial spawn turn should settle");
    }
    let requests_before = server
        .received_requests()
        .await
        .expect("received requests")
        .len();

    async fn step_for(thread: &Arc<CodexThread>) -> Arc<StepContext> {
        let turn = thread.session.new_default_turn().await;
        StepContext::for_test(turn)
    }

    let root_a_step = step_for(&root_a).await;
    let worker_step = step_for(&worker).await;
    let sub_step = step_for(&sub).await;

    // Self targeted explicitly by canonical path succeeds.
    let self_read = GetContextSettingsHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            GET_CONTEXT_SETTINGS_TOOL_NAME,
            json!({"target": "/root"}),
        ))
        .await
        .expect("root self read by path");
    let self_json: Value = serde_json::from_str(&self_read.log_output()).expect("valid json");
    assert_eq!(self_json["target"], json!("/root"));
    assert_eq!(self_json["usage"], Value::Null);

    // Seed fixed usage observation on `worker`; reads/writes must preserve it untouched.
    let seeded_usage = AgentContextUsage {
        active_tokens: 31_000,
        prepared_request_tokens: Some(31_000),
        basis: ContextTokenBasis::Usage,
        last_reduction: None,
        selected_model: Some("worker-model".to_string()),
        child_policy_enabled: Some(true),
        child_active_cap_tokens: Some(120_000),
        model_window_tokens: Some(272_000),
        observed_at: Some(1_700_000_555),
        provider_usage_at: Some(1_700_000_500),
        shake_watermark: Some(12),
    };
    worker
        .session
        .set_context_usage_snapshot_for_test(Some(seeded_usage.clone()))
        .await;

    // Direct descendant read via relative path, canonical path, and thread ID.
    for target in [
        "worker".to_string(),
        "/root/worker".to_string(),
        worker.session.thread_id.to_string(),
    ] {
        let out = GetContextSettingsHandler
            .handle(invocation(
                Arc::clone(&root_a.session),
                Arc::clone(&root_a_step),
                GET_CONTEXT_SETTINGS_TOOL_NAME,
                json!({"target": target}),
            ))
            .await
            .expect("direct child read should succeed");
        let parsed: Value = serde_json::from_str(&out.log_output()).expect("valid json");
        assert_eq!(parsed["target"], json!("/root/worker"));
        assert_eq!(
            parsed["policy"]["inherited_child_default_tokens"],
            json!(120_000)
        );
        assert_eq!(parsed["usage"]["observed_at"], json!(1_700_000_555));
        assert_eq!(parsed["usage"].get("prepared_request_tokens"), None);
        assert!(
            parsed["usage"]
                .get("shake_watermark")
                .is_none_or(Value::is_null)
        );
    }

    // Clear `sub`'s usage snapshot to prove descendant reads never fabricate observations.
    sub.session.set_context_usage_snapshot_for_test(None).await;

    // Transitive descendant read (root -> /root/worker/sub) and child -> direct grandchild.
    for (caller_thread, caller_step, target) in [
        (&root_a, &root_a_step, "worker/sub"),
        (&root_a, &root_a_step, "/root/worker/sub"),
        (&worker, &worker_step, "sub"),
    ] {
        let out = GetContextSettingsHandler
            .handle(invocation(
                Arc::clone(&caller_thread.session),
                Arc::clone(caller_step),
                GET_CONTEXT_SETTINGS_TOOL_NAME,
                json!({"target": target}),
            ))
            .await
            .expect("descendant read should succeed");
        let parsed: Value = serde_json::from_str(&out.log_output()).expect("valid json");
        assert_eq!(parsed["target"], json!("/root/worker/sub"));
        assert_eq!(parsed["usage"], Value::Null);
    }
    assert_eq!(sub.session.context_usage_snapshot().await, None);

    // Per-target update + raise above inherited 120k cap without stale min-clamping.
    let root_before = root_a.session.context_settings_snapshot().await;
    let sibling_before = worker_2.session.context_settings_snapshot().await;
    let sub_before = sub.session.context_settings_snapshot().await;
    let foreign_before = foreign_child.session.context_settings_snapshot().await;

    let update_out = UpdateContextSettingsHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
            json!({
                "target": "/root/worker",
                "shake_threshold": {"type": "tokens", "tokens": 200_000},
                "child_reduction_threshold_tokens": 250_000
            }),
        ))
        .await
        .expect("parent update on direct child");
    let updated: Value = serde_json::from_str(&update_out.log_output()).expect("valid json");
    assert_eq!(updated["target"], json!("/root/worker"));
    assert_eq!(
        updated["policy"]["effective"]["child_reduction_threshold_tokens"],
        json!(250_000)
    );
    assert_eq!(
        updated["policy"]["effective"]["shake_threshold"],
        json!({"type": "tokens", "tokens": 200_000})
    );
    assert_eq!(
        worker.session.context_usage_snapshot().await,
        Some(seeded_usage.clone())
    );
    // Parent, sibling, untouched grandchild, and foreign runtime are unaffected.
    assert_eq!(
        root_a.session.context_settings_snapshot().await,
        root_before
    );
    assert_eq!(
        worker_2.session.context_settings_snapshot().await,
        sibling_before
    );
    assert_eq!(sub.session.context_settings_snapshot().await, sub_before);
    assert_eq!(
        foreign_child.session.context_settings_snapshot().await,
        foreign_before
    );

    // Reset restores inherited 120k child baseline.
    let reset_out = UpdateContextSettingsHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
            json!({"target": "worker", "reset": true}),
        ))
        .await
        .expect("parent reset on direct child");
    let reset_json: Value = serde_json::from_str(&reset_out.log_output()).expect("valid json");
    assert_eq!(reset_json["target"], json!("/root/worker"));
    assert_eq!(
        reset_json["policy"]["effective"]["child_reduction_threshold_tokens"],
        json!(120_000)
    );
    assert_eq!(
        reset_json["policy"]["requested"],
        serde_json::to_value(ContextSettingsOverrides::default()).expect("default json")
    );
    assert_eq!(
        worker.session.context_usage_snapshot().await,
        Some(seeded_usage)
    );

    // Active-turn pending publication on a transitive descendant preserves the running task.
    let sub_turn = sub.session.new_default_turn().await;
    let sub_rev = sub_turn.current_step_settings().context_settings_revision;
    sub_turn.set_last_captured_context_settings_revision_for_test(sub_rev);
    let sub_finish = install_active_turn(&sub.session, Arc::clone(&sub_turn)).await;

    let active_update = UpdateContextSettingsHandler
        .handle(invocation(
            Arc::clone(&root_a.session),
            Arc::clone(&root_a_step),
            UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
            json!({
                "target": "/root/worker/sub",
                "post_turn_compaction_percent": 65
            }),
        ))
        .await
        .expect("parent update on active grandchild");
    let active_json: Value = serde_json::from_str(&active_update.log_output()).expect("valid json");
    assert_eq!(active_json["target"], json!("/root/worker/sub"));
    assert_eq!(active_json["snapshot"]["captured_revision"], json!(sub_rev));
    assert_eq!(
        active_json["snapshot"]["published_revision"],
        json!(sub_rev + 1)
    );
    assert_eq!(active_json["snapshot"]["pending_next_request"], json!(true));
    assert_eq!(
        sub_turn
            .current_step_settings()
            .context_settings
            .as_ref()
            .expect("published view")
            .effective
            .post_turn_compaction_percent,
        65
    );
    assert!(sub.session.active_turn.lock().await.is_some());
    sub_finish.notify_waiters();

    // Unauthorized targets must fail without side effects.
    let denied_cases: Vec<(&Arc<CodexThread>, &Arc<StepContext>, String)> = vec![
        // Prefix-collision sibling (/root/worker_2 from /root/worker) by path and ID.
        (&worker, &worker_step, "/root/worker_2".to_string()),
        (
            &worker,
            &worker_step,
            worker_2.session.thread_id.to_string(),
        ),
        // Cousin (/root/worker_2/cousin from /root/worker/sub) by path and ID.
        (&sub, &sub_step, "/root/worker_2/cousin".to_string()),
        (&sub, &sub_step, cousin.session.thread_id.to_string()),
        // Ancestors (parent and root) by path and ID.
        (&worker, &worker_step, "/root".to_string()),
        (&worker, &worker_step, root_a.session.thread_id.to_string()),
        (&sub, &sub_step, "/root/worker".to_string()),
        (&sub, &sub_step, "/root".to_string()),
        // Foreign / cross-runtime targets.
        (&root_a, &root_a_step, root_b.session.thread_id.to_string()),
        (
            &root_a,
            &root_a_step,
            foreign_child.session.thread_id.to_string(),
        ),
        // Forged / unknown targets.
        (&root_a, &root_a_step, "/root/forged".to_string()),
        (&root_a, &root_a_step, ThreadId::new().to_string()),
    ];
    for (caller_thread, caller_step, bad_target) in denied_cases {
        let read_err = GetContextSettingsHandler
            .handle(invocation(
                Arc::clone(&caller_thread.session),
                Arc::clone(caller_step),
                GET_CONTEXT_SETTINGS_TOOL_NAME,
                json!({"target": bad_target}),
            ))
            .await
            .err()
            .unwrap_or_else(|| panic!("expected read denial for {bad_target}"));
        assert!(matches!(read_err, FunctionCallError::RespondToModel(_)));

        let write_err = UpdateContextSettingsHandler
            .handle(invocation(
                Arc::clone(&caller_thread.session),
                Arc::clone(caller_step),
                UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
                json!({"target": bad_target, "shake_cold_resume": false}),
            ))
            .await
            .err()
            .unwrap_or_else(|| panic!("expected write denial for {bad_target}"));
        assert!(matches!(write_err, FunctionCallError::RespondToModel(_)));
    }
    assert_eq!(
        worker_2.session.context_settings_snapshot().await,
        sibling_before
    );
    assert_eq!(
        foreign_child.session.context_settings_snapshot().await,
        foreign_before
    );

    // Closed descendant fails explicitly by path and ID for its owning ancestor.
    root_a
        .session
        .services
        .agent_control
        .close_v2_agent(worker_2.session.thread_id)
        .await
        .expect("close worker_2");
    for closed_target in [
        "/root/worker_2".to_string(),
        worker_2.session.thread_id.to_string(),
        cousin.session.thread_id.to_string(),
    ] {
        let err = GetContextSettingsHandler
            .handle(invocation(
                Arc::clone(&root_a.session),
                Arc::clone(&root_a_step),
                GET_CONTEXT_SETTINGS_TOOL_NAME,
                json!({"target": closed_target}),
            ))
            .await
            .err()
            .expect("closed target must fail");
        let FunctionCallError::RespondToModel(message) = err else {
            panic!("expected RespondToModel error");
        };
        assert!(
            message.contains("closed"),
            "expected closed message for {closed_target}, got: {message}"
        );
    }

    // Closed non-descendant sibling/cousin targeted by path or ID must fail as not an owned
    // open descendant without leaking its closed status.
    for non_descendant_closed in [
        "/root/worker_2".to_string(),
        worker_2.session.thread_id.to_string(),
        "/root/worker_2/cousin".to_string(),
        cousin.session.thread_id.to_string(),
    ] {
        let read_err = GetContextSettingsHandler
            .handle(invocation(
                Arc::clone(&worker.session),
                Arc::clone(&worker_step),
                GET_CONTEXT_SETTINGS_TOOL_NAME,
                json!({"target": non_descendant_closed}),
            ))
            .await
            .err()
            .expect("closed sibling read must fail");
        let FunctionCallError::RespondToModel(read_msg) = read_err else {
            panic!("expected RespondToModel error");
        };
        assert!(
            read_msg.contains("not an owned open descendant") && !read_msg.contains("closed"),
            "closed sibling path/id must not leak closed status on read ({non_descendant_closed}): {read_msg}"
        );

        let write_err = UpdateContextSettingsHandler
            .handle(invocation(
                Arc::clone(&worker.session),
                Arc::clone(&worker_step),
                UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
                json!({"target": non_descendant_closed, "shake_cold_resume": false}),
            ))
            .await
            .err()
            .expect("closed sibling write must fail");
        let FunctionCallError::RespondToModel(write_msg) = write_err else {
            panic!("expected RespondToModel error");
        };
        assert!(
            write_msg.contains("not an owned open descendant") && !write_msg.contains("closed"),
            "closed sibling path/id must not leak closed status on write ({non_descendant_closed}): {write_msg}"
        );
    }

    // Unloaded open descendant fails explicitly without implicitly reloading it.
    let _ = sub.shutdown_and_wait().await;
    let state = root_a
        .session
        .services
        .local_agent_runtime
        .upgrade()
        .expect("state");
    let _ = state.remove_thread(&sub.session.thread_id).await;
    assert!(state.get_thread(sub.session.thread_id).await.is_err());

    for unloaded_target in [
        "/root/worker/sub".to_string(),
        sub.session.thread_id.to_string(),
    ] {
        let err = UpdateContextSettingsHandler
            .handle(invocation(
                Arc::clone(&root_a.session),
                Arc::clone(&root_a_step),
                UPDATE_CONTEXT_SETTINGS_TOOL_NAME,
                json!({"target": unloaded_target, "shake_cold_resume": false}),
            ))
            .await
            .err()
            .expect("unloaded target must fail");
        let FunctionCallError::RespondToModel(message) = err else {
            panic!("expected RespondToModel error");
        };
        assert!(
            message.contains("unloaded"),
            "expected unloaded message for {unloaded_target}, got: {message}"
        );
    }
    assert!(state.get_thread(sub.session.thread_id).await.is_err());

    // Zero model requests were launched by any context-settings inspect/tune/reset/denial call.
    let requests_after = server
        .received_requests()
        .await
        .expect("received requests")
        .len();
    assert_eq!(requests_after, requests_before);
}
