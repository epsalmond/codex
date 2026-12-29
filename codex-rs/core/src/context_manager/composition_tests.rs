use super::*;
use crate::agent::types::ContextReductionOutcome;
use crate::shake::watermark;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ConfigurationReasoning;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::LocalShellAction;
use codex_protocol::models::LocalShellExecAction;
use codex_protocol::models::LocalShellStatus;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use codex_utils_output_truncation::TruncationPolicy;
use pretty_assertions::assert_eq;
use std::sync::Arc;

fn msg(role: &str, text: &str) -> ResponseItem {
    ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: None,
        role: role.to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn tool_call(call_id: &str, name: &str) -> ResponseItem {
    ResponseItem::FunctionCall {
        encrypted_content: None,
        status: None,
        id: None,
        name: name.to_string(),
        namespace: None,
        arguments: r#"{"cmd":"ls"}"#.to_string(),
        encrypted_function_args: None,
        call_id: call_id.to_string(),
        internal_chat_message_metadata_passthrough: None,
    }
}

fn tool_output(call_id: &str, text: &str) -> ResponseItem {
    ResponseItem::FunctionCallOutput {
        id: None,
        call_id: Some(call_id.to_string()),
        name: None,
        namespace: None,
        output: FunctionCallOutputPayload::from_text(text.to_string()),
        internal_chat_message_metadata_passthrough: None,
    }
}

fn history_with_items(items: Vec<ResponseItem>) -> ContextManager {
    let mut history = ContextManager::default();
    history.record_items(items.iter(), TruncationPolicy::Tokens(100_000));
    history
}

fn tail_padding_items() -> Vec<ResponseItem> {
    let mut items = Vec::new();
    for index in 0..32 {
        items.push(msg(
            "assistant",
            &format!("tail {index}: {}", "padding words ".repeat(40)),
        ));
    }
    items
}

#[test]
fn classifies_all_response_item_variants_into_stable_categories() {
    assert_eq!(
        classify_response_item(&msg("system", "sys")),
        CATEGORY_SYSTEM_AND_DEVELOPER
    );
    assert_eq!(
        classify_response_item(&msg("developer", "dev")),
        CATEGORY_SYSTEM_AND_DEVELOPER
    );
    assert_eq!(
        classify_response_item(&msg("user", "hi")),
        CATEGORY_USER_MESSAGES
    );
    assert_eq!(
        classify_response_item(&msg("assistant", "ok")),
        CATEGORY_ASSISTANT_MESSAGES
    );
    assert_eq!(
        classify_response_item(&msg("custom_role", "x")),
        CATEGORY_OTHER
    );
    assert_eq!(
        classify_response_item(&ResponseItem::AgentMessage {
            id: None,
            author: "/root".to_string(),
            recipient: "/root/worker".to_string(),
            content: vec![AgentMessageInputContent::InputText {
                text: "go".to_string(),
            }],
            internal_chat_message_metadata_passthrough: None,
        }),
        CATEGORY_AGENT_MESSAGES
    );
    assert_eq!(
        classify_response_item(&tool_call("c1", "exec_command")),
        CATEGORY_TOOL_CALLS
    );
    assert_eq!(
        classify_response_item(&ResponseItem::LocalShellCall {
            encrypted_content: None,
            id: None,
            call_id: Some("c2".to_string()),
            status: LocalShellStatus::Completed,
            action: LocalShellAction::Exec(LocalShellExecAction {
                command: vec!["echo".to_string()],
                timeout_ms: None,
                working_directory: None,
                env: None,
                user: None,
            }),
            internal_chat_message_metadata_passthrough: None,
        }),
        CATEGORY_TOOL_CALLS
    );
    assert_eq!(
        classify_response_item(&tool_output("c1", "out")),
        CATEGORY_TOOL_OUTPUTS
    );
    assert_eq!(
        classify_response_item(&ResponseItem::Reasoning {
            id: None,
            summary: Vec::new(),
            content: None,
            encrypted_content: Some("x".repeat(1200)),
            internal_chat_message_metadata_passthrough: None,
        }),
        CATEGORY_REASONING
    );
    assert_eq!(
        classify_response_item(&ResponseItem::Compaction {
            id: None,
            encrypted_content: "abc".to_string(),
            internal_chat_message_metadata_passthrough: None,
        }),
        CATEGORY_COMPACTION
    );
    assert_eq!(
        classify_response_item(&ResponseItem::AdditionalTools {
            id: None,
            role: "developer".to_string(),
            tools: Arc::from([]),
        }),
        CATEGORY_TOOL_DECLARATIONS
    );
    assert_eq!(
        classify_response_item(&ResponseItem::ConfigurationUpdate {
            reasoning: ConfigurationReasoning {
                effort: codex_protocol::openai_models::ReasoningEffort::Medium,
            },
        }),
        CATEGORY_OTHER
    );
    assert_eq!(
        classify_response_item(&ResponseItem::CompactionTrigger {}),
        CATEGORY_OTHER
    );
    assert_eq!(classify_response_item(&ResponseItem::Other), CATEGORY_OTHER);
}

#[test]
fn fold_categories_combines_excess_into_other_within_cap() {
    let raw = (0..18)
        .map(|i| CompositionCategory {
            category: format!("cat_{i:02}"),
            item_count: 1,
            estimated_tokens: (i as i64 + 1) * 100,
        })
        .collect::<Vec<_>>();
    let folded = fold_categories_to_limit(raw, MAX_COMPOSITION_CATEGORIES);
    assert_eq!(folded.len(), MAX_COMPOSITION_CATEGORIES);
    assert_eq!(
        folded.iter().map(|c| c.item_count).sum::<usize>(),
        18,
        "item count total must be preserved"
    );
    assert_eq!(
        folded.iter().map(|c| c.estimated_tokens).sum::<i64>(),
        (1..=18).map(|i| i * 100).sum::<i64>(),
        "token estimate total must be preserved"
    );
    let other = folded
        .iter()
        .find(|c| c.category == CATEGORY_OTHER)
        .expect("overflow must fold into other");
    // Top 11 categories (cat_07..=cat_17) are kept; bottom 7 (cat_00..=cat_06) fold into other.
    assert_eq!(other.item_count, 7);
    assert_eq!(
        other.estimated_tokens,
        (1..=7).map(|i| i * 100).sum::<i64>()
    );
}

#[test]
fn sealed_prefix_and_prospective_shake_are_separate_and_write_no_artifacts() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = ArtifactStore::for_thread(temp.path(), "test-thread");
    let big_output = "heavy log line with padding words\n".repeat(1_200);
    let mut items = vec![
        msg(
            "user",
            "initial sealed prompt with secret-marker-do-not-leak",
        ),
        tool_call("sealed-call", "exec_command"),
        tool_output("sealed-call", &big_output),
        tool_call("unsealed-call", "exec_command"),
        tool_output("unsealed-call", &big_output),
    ];
    items.extend(tail_padding_items());
    let mut history = history_with_items(items);

    // Seal the first 3 items (user + sealed-call + sealed tool output).
    let sealed_state =
        watermark::state_for_epoch("epoch-1".to_string(), 3, history.annotated_items())
            .expect("valid sealed state");
    history.restore_shake_history_state(Some(&sealed_state));

    let snapshot = build_loaded_snapshot(
        "/root/worker".to_string(),
        TargetInspectionStatus::LoadedIdle,
        1_700_000_100,
        &history,
        /*last_context_snapshot*/ None,
        /*persistent_thread*/ true,
        &store,
        Some(ShakeMode::Elide),
    );

    // Composition covers full materialized history with no leaked content.
    let composition = snapshot.composition.as_ref().expect("composition");
    assert_eq!(
        composition.scope,
        ContextMeasurementScope::MaterializedHistory
    );
    assert_eq!(composition.basis, CompositionBasis::LocalEstimate);
    assert_eq!(composition.total_items, history.annotated_items().len());
    let serialized = serde_json::to_string(&snapshot).expect("serialize");
    assert!(!serialized.contains("secret-marker-do-not-leak"));
    assert!(!serialized.contains("heavy log line"));
    assert!(serialized.len() <= MAX_COMPOSITION_SERIALIZED_BYTES);
    assert!(approx_token_count(&serialized) <= MAX_COMPOSITION_TOKENS);

    // Sealed prefix is separate and accounts for exactly the first 3 items.
    let sealed = snapshot.sealed_prefix.as_ref().expect("sealed_prefix");
    assert!(sealed.valid);
    assert_eq!(sealed.sealed_item_count, Some(3));
    assert!(sealed.sealed_estimated_tokens.expect("sealed tokens") > 0);
    assert_eq!(
        sealed.unsealed_item_count,
        Some((history.annotated_items().len() - 3) as u64)
    );
    assert_eq!(
        sealed.sealed_estimated_tokens.unwrap() + sealed.unsealed_estimated_tokens.unwrap(),
        composition.total_estimated_tokens
    );

    // Prospective Shake only elides the 1 unsealed tool output, never the sealed one.
    let shake = snapshot
        .prospective_shake
        .as_ref()
        .expect("prospective_shake");
    assert_eq!(shake.mode, ShakeMode::Elide);
    assert_eq!(shake.watermark, Some(3));
    assert_eq!(shake.unavailable_reason, None);
    assert_eq!(shake.tool_outputs_elidable, Some(1));
    assert!(shake.estimated_removable_tokens.expect("removable") > 0);
    assert!(
        shake.estimated_removable_tokens.unwrap() < sealed.unsealed_estimated_tokens.unwrap(),
        "removable amount must exclude the protected recent tail"
    );

    // No artifacts directory or files were created on disk.
    assert!(
        std::fs::read_dir(temp.path())
            .expect("read tempdir")
            .next()
            .is_none(),
        "prospective Shake must not write recovery artifacts"
    );
    // Prepared request remains absent when none was captured.
    assert_eq!(snapshot.prepared_request, None);
}

#[test]
fn invalid_seal_and_ephemeral_elide_report_unavailable_without_fabricating_zero() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = ArtifactStore::for_thread(temp.path(), "test-thread");
    let mut history = history_with_items(vec![msg("user", "hello"), msg("assistant", "world")]);

    // Corrupt seal -> valid = false, counts are None (not 0), prospective shake unavailable.
    history.restore_shake_history_state(Some(&codex_history::ShakeHistoryState {
        epoch_id: "epoch-bad".to_string(),
        watermark: 1,
        sealed_prefix_digest: "f".repeat(40),
    }));
    let invalid = build_loaded_snapshot(
        "/root".to_string(),
        TargetInspectionStatus::LoadedIdle,
        1_700_000_200,
        &history,
        /*last_context_snapshot*/ None,
        /*persistent_thread*/ true,
        &store,
        Some(ShakeMode::Elide),
    );
    let sealed = invalid.sealed_prefix.as_ref().expect("sealed_prefix");
    assert!(!sealed.valid);
    assert_eq!(sealed.sealed_item_count, None);
    assert_eq!(sealed.sealed_estimated_tokens, None);
    assert_eq!(sealed.unsealed_item_count, None);
    assert_eq!(sealed.unsealed_estimated_tokens, None);
    let shake = invalid.prospective_shake.as_ref().expect("shake");
    assert_eq!(shake.watermark, None);
    assert_eq!(shake.estimated_removable_tokens, None);
    assert!(shake.unavailable_reason.is_some());

    // Valid seal on ephemeral thread: Elide reports unavailable with None counts (not 0),
    // while Images still works and reports counts.
    history.reset_shake_history_state();
    let ephemeral_elide = build_loaded_snapshot(
        "/root".to_string(),
        TargetInspectionStatus::LoadedIdle,
        1_700_000_201,
        &history,
        /*last_context_snapshot*/ None,
        /*persistent_thread*/ false,
        &store,
        Some(ShakeMode::Elide),
    );
    let elide_shake = ephemeral_elide.prospective_shake.as_ref().expect("shake");
    assert_eq!(elide_shake.watermark, Some(0));
    assert_eq!(elide_shake.estimated_removable_tokens, None);
    assert_eq!(elide_shake.tool_outputs_elidable, None);
    assert!(elide_shake.unavailable_reason.is_some());

    // Image mode works on ephemeral thread.
    let mut image_history = history_with_items(vec![ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: Arc::from("data:image/png;base64,AAAA"),
            },
            detail: Some(ImageDetail::Low),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }]);
    image_history.reset_shake_history_state();
    let ephemeral_images = build_loaded_snapshot(
        "/root".to_string(),
        TargetInspectionStatus::LoadedIdle,
        1_700_000_202,
        &image_history,
        /*last_context_snapshot*/ None,
        /*persistent_thread*/ false,
        &store,
        Some(ShakeMode::Images),
    );
    let img_shake = ephemeral_images.prospective_shake.as_ref().expect("shake");
    assert_eq!(img_shake.unavailable_reason, None);
    assert_eq!(img_shake.images_droppable, Some(1));
    assert!(img_shake.estimated_removable_tokens.unwrap() > 0);
}

#[test]
fn prepared_request_distinguishes_missing_unavailable_current_and_stale_provider_usage() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = ArtifactStore::for_thread(temp.path(), "test-thread");
    let mut history = history_with_items(vec![msg("user", "question"), msg("assistant", "answer")]);

    // 1. Estimate-only captured snapshot -> provider_status = Unavailable.
    let estimate_captured = AgentContextUsage {
        active_tokens: 1_200,
        basis: ContextTokenBasis::Estimate,
        last_reduction: None,
        selected_model: Some("gpt-5.6-sol".to_string()),
        child_policy_enabled: Some(true),
        child_active_cap_tokens: Some(50_000),
        model_window_tokens: Some(200_000),
        observed_at: Some(1_700_000_010),
        provider_usage_at: None,
        shake_watermark: Some(0),
        prepared_request_tokens: Some(1_150),
    };
    let est_snap = build_loaded_snapshot(
        "/root/child".to_string(),
        TargetInspectionStatus::LoadedIdle,
        1_700_000_500,
        &history,
        Some(&estimate_captured),
        /*persistent_thread*/ true,
        &store,
        /*prospective_shake_mode*/ None,
    );
    let prep = est_snap.prepared_request.as_ref().expect("prepared");
    assert_eq!(prep.scope, ContextMeasurementScope::PreparedRequest);
    assert_eq!(prep.basis, ContextTokenBasis::Estimate);
    assert_eq!(prep.provider_status, ProviderUsageStatus::Unavailable);
    assert_eq!(prep.captured_at, Some(1_700_000_010));
    assert_eq!(prep.provider_usage_at, None);
    assert_eq!(prep.estimated_tokens_since_provider_usage, None);
    assert_eq!(est_snap.prospective_shake, None);

    // 2. Provider usage recorded for all current items -> provider_status = Current.
    history.update_token_info(
        &TokenUsage {
            input_tokens: 900,
            output_tokens: 100,
            total_tokens: 1_000,
            ..TokenUsage::default()
        },
        Some(200_000),
        /*includes_reasoning*/ true,
        /*input_item_count*/ history.annotated_items().len(),
    );
    let usage_captured = AgentContextUsage {
        active_tokens: 1_000,
        basis: ContextTokenBasis::Usage,
        observed_at: Some(1_700_000_020),
        provider_usage_at: Some(1_700_000_019),
        ..estimate_captured
    };
    let current_snap = build_loaded_snapshot(
        "/root/child".to_string(),
        TargetInspectionStatus::LoadedIdle,
        1_700_000_501,
        &history,
        Some(&usage_captured),
        /*persistent_thread*/ true,
        &store,
        /*prospective_shake_mode*/ None,
    );
    let prep = current_snap.prepared_request.as_ref().expect("prepared");
    assert_eq!(prep.provider_status, ProviderUsageStatus::Current);
    assert_eq!(prep.provider_usage_at, Some(1_700_000_019));
    assert_eq!(prep.captured_at, Some(1_700_000_020));
    assert_eq!(prep.estimated_tokens_since_provider_usage, Some(0));

    // 3. Newer item appended after provider usage -> provider_status = Stale with positive delta.
    let newer = msg("user", &"newer follow-up text ".repeat(40));
    history.record_items([&newer], TruncationPolicy::Tokens(100_000));
    let stale_snap = build_loaded_snapshot(
        "/root/child".to_string(),
        TargetInspectionStatus::LoadedActive,
        1_700_000_502,
        &history,
        Some(&usage_captured),
        /*persistent_thread*/ true,
        &store,
        /*prospective_shake_mode*/ None,
    );
    assert_eq!(
        stale_snap.target_status,
        TargetInspectionStatus::LoadedActive
    );
    let prep = stale_snap.prepared_request.as_ref().expect("prepared");
    assert_eq!(prep.provider_status, ProviderUsageStatus::Stale);
    assert_eq!(prep.provider_usage_at, Some(1_700_000_019));
    assert!(prep.estimated_tokens_since_provider_usage.unwrap() > 0);
}

#[test]
fn unloaded_snapshot_omits_measurements_without_fabricating_zero() {
    let snapshot = build_unloaded_snapshot("/root/evicted".to_string(), 1_700_000_300);
    assert_eq!(snapshot.target_status, TargetInspectionStatus::Unloaded);
    assert_eq!(snapshot.composition, None);
    assert_eq!(snapshot.sealed_prefix, None);
    assert_eq!(snapshot.prepared_request, None);
    assert_eq!(snapshot.prospective_shake, None);
    assert!(snapshot.unavailable_reason.is_some());
    assert!(within_serialization_caps(&snapshot));
}

#[test]
fn enforce_snapshot_bounds_caps_bytes_tokens_and_categories_under_extreme_inputs() {
    let mut snapshot = ContextCompositionSnapshot {
        agent_name: format!("/root/{}", "verylongsegment_".repeat(40)),
        target_status: TargetInspectionStatus::LoadedActive,
        observed_at: 1_700_000_999,
        composition: Some(HistoryComposition {
            scope: ContextMeasurementScope::MaterializedHistory,
            basis: CompositionBasis::LocalEstimate,
            total_items: 100,
            total_estimated_tokens: 1_000_000,
            categories: (0..25)
                .map(|i| CompositionCategory {
                    category: format!("very_verbose_synthetic_category_name_{i:02}"),
                    item_count: 4,
                    estimated_tokens: (i as i64 + 1) * 1_000,
                })
                .collect(),
        }),
        sealed_prefix: Some(SealedPrefixSummary {
            scope: ContextMeasurementScope::MaterializedHistory,
            basis: CompositionBasis::LocalEstimate,
            valid: true,
            sealed_item_count: Some(50),
            sealed_estimated_tokens: Some(500_000),
            unsealed_item_count: Some(50),
            unsealed_estimated_tokens: Some(500_000),
        }),
        prepared_request: Some(PreparedRequestSummary {
            scope: ContextMeasurementScope::PreparedRequest,
            basis: ContextTokenBasis::Usage,
            provider_status: ProviderUsageStatus::Stale,
            active_tokens: 999_999,
            prepared_request_tokens: Some(950_000),
            model_window_tokens: Some(1_000_000),
            selected_model: Some("m".repeat(500)),
            child_policy_enabled: Some(true),
            child_active_cap_tokens: Some(500_000),
            captured_at: Some(1_700_000_900),
            provider_usage_at: Some(1_700_000_800),
            estimated_tokens_since_provider_usage: Some(49_999),
            last_reduction: Some(ContextReductionRecord {
                at: 1_700_000_700,
                before_tokens: 1_200_000,
                after_tokens: Some(600_000),
                outcome: ContextReductionOutcome::Shaken,
            }),
        }),
        prospective_shake: Some(ProspectiveShakeSummary {
            mode: ShakeMode::Elide,
            scope: ContextMeasurementScope::MaterializedHistory,
            basis: CompositionBasis::LocalEstimate,
            watermark: Some(50),
            estimated_tokens_before: Some(1_000_000),
            estimated_tokens_after: Some(750_000),
            estimated_removable_tokens: Some(250_000),
            tool_outputs_elidable: Some(12),
            text_blocks_elidable: Some(4),
            images_droppable: Some(0),
            thinking_blocks_droppable: Some(0),
            unavailable_reason: Some("r".repeat(500)),
        }),
        unavailable_reason: Some("u".repeat(500)),
    };

    enforce_snapshot_bounds(&mut snapshot);

    let categories = &snapshot
        .composition
        .as_ref()
        .expect("composition")
        .categories;
    assert!(categories.len() <= MAX_COMPOSITION_CATEGORIES);
    let serialized = serde_json::to_string(&snapshot).expect("serialize");
    assert!(
        serialized.len() <= MAX_COMPOSITION_SERIALIZED_BYTES,
        "serialized len {} exceeded {}",
        serialized.len(),
        MAX_COMPOSITION_SERIALIZED_BYTES
    );
    assert!(
        approx_token_count(&serialized) <= MAX_COMPOSITION_TOKENS,
        "serialized tokens {} exceeded {}",
        approx_token_count(&serialized),
        MAX_COMPOSITION_TOKENS
    );
}
