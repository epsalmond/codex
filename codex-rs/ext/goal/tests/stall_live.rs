#![allow(dead_code)]
#[path = "../src/stall.rs"]
mod stall;
#[path = "../src/stall_live.rs"]
mod stall_live;
#[path = "../src/stall_observation.rs"]
mod stall_observation;
#[path = "../src/stall_settings.rs"]
mod stall_settings;

use codex_protocol::models::ResponseInputItem;
use pretty_assertions::assert_eq;
use serde_json::json;
use stall::Assessment;
use stall::StallDetector;
use stall::Suspicion;
use stall_live::output_value;
use stall_observation::CallKind;
use stall_observation::CallParent;
use stall_observation::TurnObserver;
use std::num::NonZeroU32;

#[test]
fn native_text_and_custom_content_use_the_same_model_visible_body_adapter() -> anyhow::Result<()> {
    let native: ResponseInputItem = serde_json::from_value(
        json!({"type":"function_call_output","call_id":"call","output":"{\"duration\":7,\"id\":\"user-data\"}"}),
    )?;
    assert_eq!(
        output_value("read", &native),
        Some(json!("{\"duration\":7,\"id\":\"user-data\"}"))
    );
    let custom: ResponseInputItem = serde_json::from_value(
        json!({"type":"custom_tool_call_output","call_id":"call","output":"native result"}),
    )?;
    assert_eq!(
        output_value("exec", &custom),
        Some(stall_observation::model_output(
            "exec",
            stall_observation::OutputBodyKind::Custom,
            json!("native result")
        ))
    );
    Ok(())
}

#[test]
fn private_mcp_metadata_does_not_supply_or_change_observable_work() -> anyhow::Result<()> {
    let body = |text: &str, private: &str| {
        serde_json::from_value::<ResponseInputItem>(json!({
            "type":"mcp_tool_call_output", "call_id":"call", "output":{"content":[{"type":"text","text":text}],"_meta":{"private":private}}
        }))
    };
    let first = output_value("mcp.read", &body("actual result", "one")?)
        .ok_or_else(|| anyhow::anyhow!("body unavailable"))?;
    let second = output_value("mcp.read", &body("actual result", "changed hidden data")?)
        .ok_or_else(|| anyhow::anyhow!("body unavailable"))?;
    assert_eq!(first, second);
    let empty = output_value("mcp.read", &body(" ", "looks like progress")?)
        .ok_or_else(|| anyhow::anyhow!("body unavailable"))?;
    let mut observer = TurnObserver::default();
    observer.automatic();
    observer.call(
        "call",
        "mcp.read",
        &json!({}),
        CallKind::Leaf,
        CallParent::Direct,
    );
    observer.outcome("call", "mcp.read", &empty);
    assert!(!observer.finish().complete);
    Ok(())
}

#[test]
fn owned_terminal_renderer_and_structured_result_share_digest_without_rewriting_stdout()
-> anyhow::Result<()> {
    for stdout in [
        "",
        "ack",
        "{\"id\":\"user-data\",\"duration\":7,\"status\":\"pending\"}",
    ] {
        let observation = |result| {
            let mut observer = TurnObserver::default();
            observer.automatic();
            observer.call(
                "call",
                "exec_command",
                &json!({"cmd":"read status"}),
                CallKind::Leaf,
                CallParent::Direct,
            );
            observer.outcome("call", "exec_command", &result);
            observer.finish()
        };
        let structured = json!({"exit_code":0,"output":stdout,"chunk_id":"other","wall_time_seconds":1.23,"original_token_count":10});
        let rendered: ResponseInputItem = serde_json::from_value(
            json!({"type":"function_call_output","call_id":"call","output":format!("Chunk ID: changeable\nWall time: 9.1234 seconds\nProcess exited with code 0\nOriginal token count: 10\nOutput:\n{stdout}")}),
        )?;
        let adapted =
            output_value("functions.exec_command", &rendered).expect("owned terminal body");
        assert_eq!(adapted["output"], json!(stdout));
        assert_eq!(observation(adapted), observation(structured));
    }
    Ok(())
}

#[test]
fn terminal_header_near_misses_and_user_text_do_not_lose_content() {
    for text in [
        "Wall time: NaN seconds\nOutput:\nack",
        "Wall time: 1.0000 seconds\nUnexpected metadata\nOutput:\nack",
        "Wall time: 1.0000 seconds\nProcess exited with code nope\nOutput:\nack",
    ] {
        assert_eq!(
            stall_observation::model_output(
                "exec_command",
                stall_observation::OutputBodyKind::Function,
                json!(text)
            ),
            json!(text)
        );
    }
    let text = "Chunk ID: user-data\nWall time: 1.0000 seconds\nOutput:\nack";
    assert_eq!(
        stall_observation::model_output(
            "read",
            stall_observation::OutputBodyKind::Function,
            json!(text)
        ),
        json!(text)
    );
}

#[test]
fn running_terminal_header_accepts_optional_work_kind_and_matches_structured_digest()
-> anyhow::Result<()> {
    let observe = |tool: &str, result| {
        let mut observer = TurnObserver::default();
        observer.automatic();
        observer.call(
            "call",
            tool,
            &json!({"session_id": 7, "chars": "", "yield_time_ms": 5000}),
            CallKind::Leaf,
            CallParent::Direct,
        );
        observer.outcome("call", tool, &result);
        observer.finish()
    };

    let mut observations = Vec::new();
    for work_kind in [Some("task"), Some("service"), None] {
        let work_kind_line = work_kind
            .map(|kind| format!("Work kind: {kind}\n"))
            .unwrap_or_default();
        let text = format!(
            "Chunk ID: chunk-a\nWall time: 5.0010 seconds\n{work_kind_line}Process running with session ID 7\nOriginal token count: 0\nOutput:\n"
        );
        let rendered: ResponseInputItem = serde_json::from_value(json!({
            "type": "function_call_output",
            "call_id": "call",
            "output": text,
        }))?;
        let adapted = output_value("functions.write_stdin", &rendered)
            .ok_or_else(|| anyhow::anyhow!("owned terminal body"))?;
        let mut expected = json!({
            "chunk_id": "chunk-a",
            "wall_time_seconds": 5.001,
            "session_id": 7,
            "original_token_count": 0,
            "output": "",
        });
        let mut structured = serde_json::Map::new();
        if let Some(kind) = work_kind {
            // Match UnifiedExecCodeModeResult field order under serde_json/preserve_order.
            expected["work_kind"] = json!(kind);
            structured.insert("work_kind".to_owned(), json!(kind));
        }
        structured.insert("chunk_id".to_owned(), json!("chunk-b"));
        structured.insert("wall_time_seconds".to_owned(), json!(1.25));
        structured.insert("session_id".to_owned(), json!(99));
        structured.insert("original_token_count".to_owned(), json!(0));
        structured.insert("output".to_owned(), json!(""));
        let structured = serde_json::Value::Object(structured);
        assert_eq!(adapted, expected);
        let observation = observe("write_stdin", adapted);
        assert_eq!(observation, observe("write_stdin", structured));
        observations.push(observation);
    }

    assert_ne!(observations[0], observations[1]);
    assert_ne!(observations[0], observations[2]);
    assert_ne!(observations[1], observations[2]);

    let threshold = NonZeroU32::MIN.saturating_add(/*rhs*/ 2);
    let mut detector = StallDetector::default();
    for index in 1..=4 {
        let rendered: ResponseInputItem = serde_json::from_value(json!({
            "type": "function_call_output",
            "call_id": "call",
            "output": format!(
                "Chunk ID: poll-{index}\nWall time: {index}.0010 seconds\nWork kind: task\nProcess running with session ID 7\nOriginal token count: 0\nOutput:\n"
            ),
        }))?;
        let adapted = output_value("write_stdin", &rendered)
            .ok_or_else(|| anyhow::anyhow!("owned terminal body"))?;
        let actual = detector.observe(
            &index.to_string(),
            observe("write_stdin", adapted),
            threshold,
        );
        assert_eq!(
            actual,
            if index == 1 {
                Assessment::NotSuspected
            } else {
                Assessment::Suspected {
                    reason: Suspicion::RepeatedActions,
                    streak: index - 1,
                    threshold_reached: index == 4,
                }
            }
        );
    }
    Ok(())
}

#[test]
fn terminal_header_rejects_unknown_or_misplaced_work_kind() {
    for text in [
        "Chunk ID: abc\nWall time: 1.0000 seconds\nWork kind: daemon\nProcess running with session ID 7\nOutput:\n",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nWork kind: \nProcess running with session ID 7\nOutput:\n",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nWork kind: TASK\nProcess running with session ID 7\nOutput:\n",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nWork kind: task\nOutput:\nack",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nWork kind: service\nOutput:\nack",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nWork kind: task\nProcess exited with code 0\nOutput:\nack",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nProcess exited with code 0\nWork kind: task\nOutput:\nack",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nWork kind: daemon\nProcess exited with code 0\nOutput:\nack",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nProcess exited with code 0\nWork kind: daemon\nOutput:\nack",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nProcess running with session ID 7\nWork kind: task\nOutput:\n",
        "Chunk ID: abc\nWall time: 1.0000 seconds\nWork kind: task\nWork kind: task\nProcess running with session ID 7\nOutput:\n",
    ] {
        assert_eq!(
            stall_observation::model_output(
                "exec_command",
                stall_observation::OutputBodyKind::Function,
                json!(text)
            ),
            json!(text),
            "expected near-miss header to remain verbatim: {text:?}"
        );
    }

    let exited =
        "Chunk ID: abc\nWall time: 1.0000 seconds\nProcess exited with code 0\nOutput:\nack";
    assert_eq!(
        stall_observation::model_output(
            "exec_command",
            stall_observation::OutputBodyKind::Function,
            json!(exited)
        ),
        json!({
            "chunk_id": "abc",
            "wall_time_seconds": 1.0,
            "exit_code": 0,
            "output": "ack",
        })
    );
}
