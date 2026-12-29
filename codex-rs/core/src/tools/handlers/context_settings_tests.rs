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

    // Unknown field on read is rejected.
    let read_err = GetContextSettingsHandler
        .handle(invocation(
            Arc::clone(&session),
            Arc::clone(&step),
            GET_CONTEXT_SETTINGS_TOOL_NAME,
            json!({"target": "/root/child"}),
        ))
        .await
        .err()
        .expect("unknown field on read must fail");
    assert!(matches!(read_err, FunctionCallError::RespondToModel(_)));

    let invalid_payloads = vec![
        json!({}),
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
