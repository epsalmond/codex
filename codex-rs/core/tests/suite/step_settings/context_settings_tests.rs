use super::*;
use codex_config::config_toml::AutoShakeThresholdToml;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::context_settings::CompactionThreshold;
use codex_protocol::context_settings::ContextSettingsOverrides;
use codex_protocol::context_settings::ContextSettingsState;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed_with_tokens;
use pretty_assertions::assert_eq;

#[test_case::test_case(None, AutoCompactTokenLimitScope::Total; "saved_tokens_total")]
#[test_case::test_case(None, AutoCompactTokenLimitScope::BodyAfterPrefix; "saved_tokens_body")]
#[test_case::test_case(Some(CompactionThreshold::ModelDefault), AutoCompactTokenLimitScope::Total; "destination_model_default_total")]
#[test_case::test_case(Some(CompactionThreshold::ModelDefault), AutoCompactTokenLimitScope::BodyAfterPrefix; "destination_model_default_body")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_child_keeps_saved_compaction_limit(
    threshold: Option<CompactionThreshold>,
    scope: AutoCompactTokenLimitScope,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut initial = step_settings_test()
        .with_session_source(SessionSource::SubAgent(SubAgentSource::Other(
            "context-settings-worker".into(),
        )))
        .with_config(move |config| {
            config.context_settings = Some(ContextSettingsState {
                overrides: ContextSettingsOverrides {
                    compaction_threshold: threshold,
                    ..Default::default()
                },
                ..Default::default()
            });
            for model in &mut config
                .model_catalog
                .as_mut()
                .expect("step_settings_test configures a model catalog")
                .models
            {
                model.auto_compact_token_limit = Some(if model.slug == MODEL_B {
                    30_000
                } else {
                    80_000
                });
            }
            config.model_context_window = Some(100_000);
            config.model_auto_compact_token_limit = Some(30_000);
            config.model_auto_compact_token_limit_scope = scope;
            config.subagent_context_reduction.enabled = threshold.is_some();
            config.subagent_context_reduction.threshold_tokens = 60_000;
            config.auto_shake.threshold = Some(AutoShakeThresholdToml::Off);
        })
        .build_with_auto_env(&server)
        .await?;
    let started = initial
        .thread_manager
        .start_thread(StartThreadOptions {
            history_mode: Some(ThreadHistoryMode::Legacy),
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "pause_context_test".into(),
                description: "Wait for a context settings update.".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
                defer_loading: false,
                output_schema: None,
            })],
            ..StartThreadOptions::new(initial.config.clone())
        })
        .await?;
    initial.codex.shutdown_and_wait().await?;
    initial.codex = started.thread;
    initial.session_configured = started.session_configured;
    initial.codex.checkpoint_thread_settings().await?;
    let resumed = step_settings_test()
        .with_config(move |config| {
            config.model_context_window = Some(100_000);
            config.model_auto_compact_token_limit = Some(80_000);
            for model in &mut config
                .model_catalog
                .as_mut()
                .expect("step_settings_test configures a model catalog")
                .models
            {
                model.auto_compact_token_limit = Some(if model.slug == MODEL_B {
                    30_000
                } else {
                    80_000
                });
            }
            config.model_auto_compact_token_limit_scope = scope;
            config.subagent_context_reduction.enabled = false;
            config.auto_shake.threshold = Some(AutoShakeThresholdToml::Off);
        })
        .restart_with_auto_env(&server, &initial)
        .await?;
    let requests = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("pause-response"),
                ev_function_call("pause-call", "pause_context_test", "{}"),
                ev_completed_with_tokens("pause-response", /*total_tokens*/ 1_000),
            ]),
            sse(vec![
                ev_response_created("switched-response"),
                ev_function_call("switched-call", "pause_context_test", "{}"),
                ev_completed_with_tokens("switched-response", /*total_tokens*/ 40_000),
            ]),
            sse(vec![
                serde_json::json!({
                    "type": "response.output_item.done",
                    "item": {"type": "compaction", "encrypted_content": "Saved context summary"}
                }),
                ev_completed_with_tokens("compact-summary", /*total_tokens*/ 1_000),
            ]),
            sse_completed("done-response"),
        ],
    )
    .await;
    resumed
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "pause before continuing".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    for step in 0..2 {
        let paused = wait_for_event_match(&resumed.codex, |event| match event {
            EventMsg::DynamicToolCallRequest(request) => Some(request.clone()),
            _ => None,
        })
        .await;
        if step == 0 {
            apply_turn_settings(
                &resumed.codex,
                &paused.turn_id,
                TurnSettingsUpdate {
                    model: Some(MODEL_B.to_string()),
                    ..Default::default()
                },
            )
            .await?;
        }
        resumed
            .codex
            .submit(Op::DynamicToolResponse {
                id: paused.call_id,
                response: DynamicToolResponse {
                    content_items: vec![DynamicToolCallOutputContentItem::InputText {
                        text: "continue".into(),
                    }],
                    success: true,
                },
            })
            .await?;
    }
    wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = requests.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| (
                request.body_json()["model"]
                    .as_str()
                    .expect("each responses request identifies its model with a string")
                    .to_string(),
                request.inputs_of_type("compaction_trigger").len(),
            ))
            .collect::<Vec<_>>(),
        vec![
            (MODEL_A.to_string(), 0),
            (MODEL_B.to_string(), 0),
            (MODEL_A.to_string(), 1),
            (MODEL_B.to_string(), 0),
        ]
    );
    resumed.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_context_tools_work_with_collaboration_disabled_and_apply_at_next_request_boundary()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = step_settings_test()
        .with_config(|config| {
            config
                .features
                .disable(codex_features::Feature::Collab)
                .expect("disable collab");
            config
                .features
                .disable(codex_features::Feature::MultiAgentV2)
                .expect("disable multi_agent_v2");
            config.model_context_window = Some(100_000);
            config.model_auto_compact_token_limit = Some(80_000);
            config.model_post_turn_compact_threshold_percent = 0;
            config.auto_shake.threshold = Some(AutoShakeThresholdToml::Off);
        })
        .build_with_auto_env(&server)
        .await?;

    // Idle read leaves captured usage unavailable.
    assert_eq!(test.codex.context_usage_snapshot().await, None);
    let initial_snapshot = test.codex.context_settings_snapshot().await;
    assert_eq!(initial_snapshot.captured_revision, None);
    assert!(!initial_snapshot.pending_next_request);

    let requests = mount_sse_sequence(
        &server,
        vec![
            // Step 1: agent updates its own post-turn compaction threshold to 50%.
            sse(vec![
                ev_response_created("step-1"),
                ev_function_call(
                    "update-1",
                    "update_context_settings",
                    &serde_json::json!({
                        "post_turn_compaction_percent": 50,
                        "compaction_threshold": {"type": "tokens", "tokens": 60000}
                    })
                    .to_string(),
                ),
                ev_completed_with_tokens("step-1", /*total_tokens*/ 55_000),
            ]),
            // Step 2: agent reads back its settings (now captured at revision 2) and finishes.
            sse(vec![
                ev_response_created("step-2"),
                ev_function_call("read-2", "get_context_settings", "{}"),
                ev_completed_with_tokens("step-2", /*total_tokens*/ 56_000),
            ]),
            // Step 3: final assistant reply; post-turn compaction triggers at 50% of 95k usable window.
            sse(vec![
                ev_response_created("step-3"),
                ev_assistant_message("msg-3", "done"),
                ev_completed_with_tokens("step-3", /*total_tokens*/ 57_000),
            ]),
            // Post-turn compaction request triggered by the live-updated 50% threshold.
            sse(vec![
                serde_json::json!({
                    "type": "response.output_item.done",
                    "item": {"type": "compaction", "encrypted_content": "Post-turn summary"}
                }),
                ev_completed_with_tokens("post-turn-compact", /*total_tokens*/ 2_000),
            ]),
        ],
    )
    .await;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Tune your own context settings".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = requests.requests();
    assert_eq!(
        requests.len(),
        4,
        "expected 3 sampling steps plus 1 post-turn compaction triggered by live setting"
    );
    // Verify step 1's update tool output reported pending_next_request = true.
    let step2_outputs = requests[1].function_call_output_text("update-1");
    let update_json: serde_json::Value =
        serde_json::from_str(step2_outputs.as_deref().expect("update-1 output"))?;
    assert_eq!(update_json["applies_at"], "next_uncaptured_request");
    assert_eq!(update_json["snapshot"]["pending_next_request"], true);
    assert_eq!(
        update_json["snapshot"]["published_revision"],
        initial_snapshot.published_revision + 1
    );
    assert_eq!(
        update_json["snapshot"]["captured_revision"],
        initial_snapshot.published_revision
    );

    // Verify step 2's read tool output reported pending_next_request = false (revision consumed).
    let step3_outputs = requests[2].function_call_output_text("read-2");
    let read_json: serde_json::Value =
        serde_json::from_str(step3_outputs.as_deref().expect("read-2 output"))?;
    assert_eq!(read_json["snapshot"]["pending_next_request"], false);
    assert_eq!(
        read_json["snapshot"]["captured_revision"],
        initial_snapshot.published_revision + 1
    );
    assert_eq!(
        read_json["policy"]["effective"]["post_turn_compaction_percent"],
        50
    );
    // Request 4 is the post-turn compaction triggered by the live-updated 50% threshold.
    assert_eq!(requests[3].inputs_of_type("compaction_trigger").len(), 1);

    // Settings survive into subsequent thread snapshot readback.
    let after = test.codex.context_settings().await;
    assert_eq!(after.effective.post_turn_compaction_percent, 50);
    assert_eq!(
        after.effective.compaction_threshold,
        CompactionThreshold::Tokens { tokens: 60_000 }
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_self_update_migrates_prepared_admission_and_context_observation_mid_turn()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = step_settings_test()
        .with_session_source(SessionSource::SubAgent(SubAgentSource::Other(
            "self-tuning-child".into(),
        )))
        .with_config(|config| {
            config.model_context_window = Some(100_000);
            config.model_auto_compact_token_limit = Some(90_000);
            config.subagent_context_reduction.enabled = true;
            config.subagent_context_reduction.threshold_tokens = 30_000;
            config.auto_shake.threshold = Some(AutoShakeThresholdToml::Off);
        })
        .build_with_auto_env(&server)
        .await?;

    let requests = mount_sse_sequence(
        &server,
        vec![
            // Step 1 starts under the initial 30k child cap and raises its own cap to 80k.
            sse(vec![
                ev_response_created("child-step-1"),
                ev_function_call(
                    "raise-cap",
                    "update_context_settings",
                    &serde_json::json!({
                        "child_reduction_threshold_tokens": 80000
                    })
                    .to_string(),
                ),
                ev_completed_with_tokens("child-step-1", /*total_tokens*/ 40_000),
            ]),
            // Step 2 runs at 40k tokens — previously over 30k cap, now admitted under 80k without compacting.
            sse(vec![
                ev_response_created("child-step-2"),
                ev_assistant_message("child-done", "finished without spurious compaction"),
                ev_completed_with_tokens("child-step-2", /*total_tokens*/ 42_000),
            ]),
        ],
    )
    .await;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Raise child threshold mid-turn".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = requests.requests();
    assert_eq!(
        requests.len(),
        2,
        "step 2 should proceed under the raised 80k cap without compacting"
    );
    assert_eq!(requests[1].inputs_of_type("compaction_trigger").len(), 0);

    // Context observation captured on step 2 reflects the live 80k child cap, not frozen 30k turn.config.
    let usage = test
        .codex
        .context_usage_snapshot()
        .await
        .expect("step 2 captured usage snapshot");
    assert_eq!(usage.child_policy_enabled, Some(true));
    assert_eq!(usage.child_active_cap_tokens, Some(80_000));

    test.codex.shutdown_and_wait().await?;
    Ok(())
}
