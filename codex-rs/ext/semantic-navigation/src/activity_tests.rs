#![allow(clippy::unwrap_used, reason = "test fixtures must be valid")]

use std::fs;

use serde_json::json;

use super::*;

#[tokio::test]
async fn records_missing_provider_usage_and_actual_nested_tool_calls_on_a_child_turn() {
    let home = tempfile::tempdir().unwrap();
    let root = SessionId::new();
    let child = ThreadId::new();
    let turn = ExtensionData::new(SessionId::new().to_string());
    let activity = TrialActivity::new(home.path().to_path_buf(), root, child);
    activity.start(&turn);
    ActivityContributor.on_model_response_completed(&turn, /*usage_reported*/ true);
    ActivityContributor.on_model_response_completed(&turn, /*usage_reported*/ false);
    activity.navigation_call(turn.level_id(), &ToolCallSource::Direct);
    activity.navigation_call(
        turn.level_id(),
        &ToolCallSource::CodeMode {
            cell_id: "cell".to_owned(),
            runtime_tool_call_id: "call".to_owned(),
        },
    );
    activity.finish(&turn).await.unwrap();
    activity.finish(&turn).await.unwrap();

    let dir = private_receipt_dir(
        home.path(),
        &["turns", &child.to_string()],
        /*create*/ false,
    )
    .unwrap();
    let path = dir.join(format!("{}.json", turn.level_id()));
    let mut receipt: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(
        receipt
            .as_object_mut()
            .unwrap()
            .remove("elapsed_ms")
            .unwrap()
            .is_u64()
    );
    assert_eq!(
        receipt,
        json!({
            "version": 1,
            "root_id": root,
            "thread_id": child,
            "turn_id": turn.level_id(),
            "completed_responses": 2,
            "responses_with_usage": 1,
            "navigation_calls": {"direct": 1, "code_mode": 1}
        })
    );
}
