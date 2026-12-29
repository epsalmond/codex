use super::*;
use crate::context_manager::composition::CompositionBasis;
use crate::context_manager::composition::ContextCompositionSnapshot;
use crate::context_manager::composition::ContextMeasurementScope;
use crate::context_manager::composition::MAX_COMPOSITION_CATEGORIES;
use crate::context_manager::composition::MAX_COMPOSITION_SERIALIZED_BYTES;
use crate::context_manager::composition::MAX_COMPOSITION_TOKENS;
use crate::context_manager::composition::TargetInspectionStatus;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::state::ActiveTurn;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_code_mode::CodeModeToolResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_token_count;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

fn make_invocation(
    session: Arc<crate::session::session::Session>,
    turn: Arc<crate::session::turn_context::TurnContext>,
    args: serde_json::Value,
) -> ToolInvocation {
    ToolInvocation {
        session,
        step_context: StepContext::for_test(turn),
        cancellation_token: CancellationToken::new(),
        tracker: Arc::new(Mutex::new(TurnDiffTracker::default())),
        call_id: "comp-call-1".into(),
        tool_name: ToolName::plain(GET_CONTEXT_COMPOSITION_TOOL_NAME),
        payload: ToolPayload::Function {
            arguments: args.to_string(),
        },
        source: ToolCallSource::Direct,
        native_call: None,
        environments: Default::default(),
    }
}

fn extract_snapshot(
    output: Box<dyn ToolOutput>,
    payload: &ToolPayload,
) -> (ContextCompositionSnapshot, String) {
    assert!(output.success_for_logging());
    let ResponseInputItem::FunctionCallOutput { output: body, .. } =
        output.to_response_item("comp-call-1", payload)
    else {
        panic!("expected FunctionCallOutput");
    };
    let text = body.body.to_text().expect("text output");
    let code_mode = output.code_mode_result(payload);
    let json_value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
    assert_eq!(code_mode, CodeModeToolResult::Json(json_value));
    let snapshot: ContextCompositionSnapshot =
        serde_json::from_str(&text).expect("valid ContextCompositionSnapshot");
    (snapshot, text)
}

#[tokio::test]
async fn rejects_unknown_fields_and_invalid_arguments() {
    let (session, turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    // Forged caller field must be rejected by deny_unknown_fields.
    let err = Handler
        .handle(make_invocation(
            Arc::clone(&session),
            Arc::clone(&turn),
            json!({ "caller": "/root/other" }),
        ))
        .await
        .err()
        .expect("unknown field must be rejected");
    assert!(err.to_string().contains("unknown field"), "got: {err}");

    // shake_mode without include_prospective_shake=true must be rejected.
    let err = Handler
        .handle(make_invocation(
            Arc::clone(&session),
            Arc::clone(&turn),
            json!({ "shake_mode": "images" }),
        ))
        .await
        .err()
        .expect("shake_mode without opt-in must be rejected");
    assert!(
        err.to_string()
            .contains("shake_mode requires include_prospective_shake=true"),
        "got: {err}"
    );

    // Empty target string must be rejected.
    let err = Handler
        .handle(make_invocation(session, turn, json!({ "target": "   " })))
        .await
        .err()
        .expect("empty target must be rejected");
    assert!(
        err.to_string().contains("target must not be empty"),
        "got: {err}"
    );
}

#[tokio::test]
async fn self_inspection_during_active_turn_has_zero_side_effects_and_respects_bounds() {
    let (session, turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    // Populate history with a tool call/output and a tail so prospective Shake finds elidable work.
    {
        let big = "tool output line with padding words\n".repeat(1_200);
        let mut items = vec![
            ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "inspect me without leaking this secret-body-text".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: "exec_command".to_string(),
                namespace: None,
                arguments: "{}".to_string(),
                encrypted_function_args: None,
                call_id: "c1".to_string(),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::FunctionCallOutput {
                id: None,
                call_id: Some("c1".to_string()),
                name: None,
                namespace: None,
                output: FunctionCallOutputPayload::from_text(big),
                internal_chat_message_metadata_passthrough: None,
            },
        ];
        for i in 0..32 {
            items.push(ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "assistant".to_string(),
                content: vec![ContentItem::InputText {
                    text: format!("tail {i}: {}", "more padding words ".repeat(35)),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            });
        }
        session
            .record_conversation_items(&turn, turn.model_info().as_ref(), &items)
            .await;
    }

    // Mark an active turn to verify inspection works during active work.
    *session.active_turn.lock().await = Some(ActiveTurn::default());

    // Capture pre-inspection state to verify zero side effects.
    let history_before = session.clone_history().await;
    let items_before = history_before.annotated_items().to_vec();
    let watermark_before = history_before.shake_history_state().clone();
    let history_version_before = history_before.history_version();
    let snapshot_before = session.context_usage_snapshot().await;
    assert_eq!(snapshot_before, None);

    let payload = ToolPayload::Function {
        arguments: json!({
            "include_prospective_shake": true,
            "shake_mode": "elide"
        })
        .to_string(),
    };
    let output = Handler
        .handle(make_invocation(
            Arc::clone(&session),
            Arc::clone(&turn),
            json!({
                "include_prospective_shake": true,
                "shake_mode": "elide"
            }),
        ))
        .await
        .expect("self inspection during active turn must succeed");

    let (snapshot, serialized) = extract_snapshot(output, &payload);
    assert_eq!(snapshot.agent_name, "/root");
    assert_eq!(snapshot.target_status, TargetInspectionStatus::LoadedActive);
    assert_eq!(snapshot.prepared_request, None);

    let comp = snapshot.composition.as_ref().expect("composition");
    assert_eq!(comp.scope, ContextMeasurementScope::MaterializedHistory);
    assert_eq!(comp.basis, CompositionBasis::LocalEstimate);
    assert_eq!(comp.total_items, items_before.len());
    assert!(comp.categories.len() <= MAX_COMPOSITION_CATEGORIES);
    assert!(!serialized.contains("secret-body-text"));
    assert!(serialized.len() <= MAX_COMPOSITION_SERIALIZED_BYTES);
    assert!(approx_token_count(&serialized) <= MAX_COMPOSITION_TOKENS);

    let sealed = snapshot.sealed_prefix.as_ref().expect("sealed_prefix");
    assert!(sealed.valid);
    assert_eq!(sealed.sealed_item_count, Some(0));

    let shake = snapshot
        .prospective_shake
        .as_ref()
        .expect("prospective_shake");
    assert_eq!(shake.mode, ShakeMode::Elide);
    assert_eq!(shake.watermark, Some(0));
    assert_eq!(shake.tool_outputs_elidable, Some(1));
    assert!(shake.estimated_removable_tokens.unwrap() > 0);

    // Verify ZERO side effects on history, watermark, history_version, or last_context_snapshot.
    let history_after = session.clone_history().await;
    assert_eq!(history_after.annotated_items(), items_before.as_slice());
    assert_eq!(history_after.shake_history_state(), &watermark_before);
    assert_eq!(session.context_usage_snapshot().await, None);
    assert_eq!(history_after.history_version(), history_version_before);
}
