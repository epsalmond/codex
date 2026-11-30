use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex_exec::test_codex_exec;
use serde_json::Value;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_jsonl_reports_one_complete_turn() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let review = r#"{"findings":[],"overall_correctness":"correct","overall_explanation":"Looks good.","overall_confidence_score":1.0}"#;
    let mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("response-review"),
            responses::ev_assistant_message("message-review", review),
            responses::ev_completed("response-review"),
        ]),
    )
    .await;
    let test = test_codex_exec();
    let output = test
        .cmd_with_server(&server)
        .args([
            "--skip-git-repo-check",
            "--json",
            "review",
            "Review this change",
        ])
        .output()?;
    assert!(output.status.success(), "exec review failed: {output:?}");
    mock.single_request();
    let stdout = String::from_utf8(output.stdout)?;
    let events = stdout
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let turns = events
        .iter()
        .filter_map(|event| match event["type"].as_str() {
            Some("turn.started") => Some("started"),
            Some("turn.completed") => Some("completed"),
            Some("turn.failed") => Some("failed"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(turns, ["started", "completed"], "{stdout}");
    Ok(())
}
