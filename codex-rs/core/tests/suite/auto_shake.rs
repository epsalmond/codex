//! Integration coverage for automatic shake at the pre-sampling point.
//!
//! Follows the `shake_artifacts` pattern: a wiremock Responses server, an
//! injected history with one oversized tool output, and assertions on the exact
//! request bodies the model saw.

use anyhow::Context;
use anyhow::Result;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ShakeMode;
use codex_protocol::user_input::UserInput;
use codex_state::LogQuery;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::fs::FileTimes;
use std::fs::OpenOptions;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use tempfile::TempDir;
use tracing_subscriber::prelude::*;

/// Marker planted in the oversized tool output. Auto-shake must replace it with a
/// recovery placeholder before the next sampling request.
const AUTO_SHAKE_MARKER: &str = "AUTO_SHAKE_ELIDE_ME";

/// Resolved context window for the test model. 60% (the gpt-5.6 default
/// threshold) is 60_000; auto-compaction would not fire until 90_000, so the
/// 70_000-token usage reported below isolates the auto-shake path.
const TEST_CONTEXT_WINDOW: i64 = 100_000;

/// Test builder for `gpt-5.6-luna` with a raised tool-output truncation limit
/// so injected oversized tool outputs are not truncated down to the model's
/// default 10k-token limit at record time (which would otherwise drop their
/// share of the thread's history below `DEFAULT_MIN_ELIDABLE_PERCENT`).
fn auto_shake_codex() -> TestCodexBuilder {
    test_codex()
        .with_model("gpt-5.6-luna")
        .with_model_info_override("gpt-5.6-luna", |model| {
            model.truncation_policy = TruncationPolicyConfig::tokens(/*limit*/ 96_000);
        })
}

fn ev_completed_with_input_tokens(id: &str, input_tokens: i64) -> Value {
    json!({
        "type": "response.completed",
        "response": {
            "id": id,
            "usage": {
                "input_tokens": input_tokens,
                "input_tokens_details": null,
                "output_tokens": 10,
                "output_tokens_details": null,
                "total_tokens": input_tokens + 10
            }
        }
    })
}

fn oversized_history() -> Result<Vec<ResponseItem>> {
    // A large tool output, then a large plain-text assistant tail. Plain text is
    // never elided, so the tail both survives and pushes the tool output past
    // the protected recent window (`AUTO_PROTECT_TOKENS`, 16_000 tokens for the
    // automatic trigger under test here).
    Ok(vec![
        serde_json::from_value(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "run the big command"}]
        }))?,
        serde_json::from_value(json!({
            "type": "function_call",
            "id": "call-item",
            "call_id": "auto-shake-exec",
            "name": "exec_command",
            "arguments": "{}"
        }))?,
        serde_json::from_value(json!({
            "type": "function_call_output",
            "call_id": "auto-shake-exec",
            // 20 bytes * 4_500 = 90_000 bytes (~22_500 tokens): large enough to
            // clear `DEFAULT_MIN_ELIDABLE_PERCENT` (30%) alongside initial
            // context + the 19_500-token protected tail, while keeping the
            // unmeasured pre-turn-1 total (~53k tokens) below the 60_000-token
            // 60% threshold so turn 1 still sends the full output.
            "output": format!("{AUTO_SHAKE_MARKER}\n").repeat(/*n*/ 4_500)
        }))?,
        serde_json::from_value(json!({
            "type": "message",
            "role": "assistant",
            // "tail context " is 13 bytes; 6_000 reps ~= 19_500 tokens at 4
            // bytes/token, comfortably past `AUTO_PROTECT_TOKENS` (16_000) so
            // the oversized tool output above still falls outside the
            // protected tail.
            "content": [{"type": "output_text", "text": "tail context ".repeat(/*n*/ 6_000)}]
        }))?,
    ])
}

/// With auto-shake enabled the second turn's request must no longer carry the
/// oversized tool output, and a recovery artifact must exist. With auto-shake
/// disabled the same thread keeps the full output.
///
/// gpt-5.6's built-in default threshold is now an absolute 160,000 tokens
/// (see `absolute_threshold_fires_at_the_configured_token_count` for that),
/// so this test explicitly overrides gpt-5.6 to a percent threshold to keep
/// exercising the elision behavior at the same, smaller token counts as
/// before.
#[test_case::test_case(true; "enabled")]
#[test_case::test_case(false; "disabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_shake_elides_before_the_next_sampling_request(enabled: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = Box::pin(core_test_support::responses::start_mock_server()).await;
    // Turn 1 reports usage above the 60% threshold; turn 2 is where auto-shake
    // decides, because pre-sampling reads the usage the previous turn recorded.
    let request_log = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("m1", "first"),
                ev_completed_with_input_tokens("r1", /*input_tokens*/ 70_000),
            ]),
            sse(vec![
                ev_assistant_message("m2", "second"),
                ev_completed_with_input_tokens("r2", /*input_tokens*/ 70_000),
            ]),
        ],
    )
    .await;

    let mut builder = auto_shake_codex().with_config(move |config| {
        config.model_context_window = Some(TEST_CONTEXT_WINDOW);
        // gpt-5.6's built-in default is now an explicit absolute
        // threshold, which wins over any global override, so disabling
        // (or re-enabling at 60%) requires an explicit per-family entry.
        let threshold = if enabled {
            codex_config::config_toml::AutoShakeThresholdToml::Percent(60)
        } else {
            codex_config::config_toml::AutoShakeThresholdToml::Off
        };
        config.auto_shake.models.insert(
            "gpt-5.6".to_string(),
            codex_core::config::AutoShakeModelConfig {
                threshold: Some(threshold),
                min_elidable_percent: None,
            },
        );
    });
    let fixture = Box::pin(builder.build_with_auto_env(&server)).await?;
    Box::pin(fixture.codex.inject_response_items(oversized_history()?)).await?;

    for message in ["first prompt", "second prompt"] {
        Box::pin(
            fixture
                .codex
                .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                    text: message.to_string(),
                    text_elements: Vec::new(),
                }])),
        )
        .await?;
        if enabled && message == "second prompt" {
            // The auto marker distinguishes this from a manual `/shake` notice.
            Box::pin(wait_for_event(&fixture.codex, |event| {
                matches!(event, EventMsg::Warning(warning)
                    if warning.message.starts_with("⛭ shake (auto):"))
            }))
            .await;
        }
        Box::pin(wait_for_event(&fixture.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        }))
        .await;
    }

    let requests = request_log.requests();
    let bodies: Vec<String> = requests
        .iter()
        .map(|request| request.body_json().to_string())
        .collect();
    assert_eq!(
        bodies.len(),
        2,
        "auto-shake must not add a model request, and must not trigger compaction"
    );
    assert!(
        bodies[0].contains(AUTO_SHAKE_MARKER),
        "the first turn should still carry the full tool output"
    );

    let artifacts = fixture
        .codex_home_path()
        .join("artifacts")
        .join(fixture.session_configured.thread_id.to_string());
    if enabled {
        assert!(
            !bodies[1].contains(AUTO_SHAKE_MARKER),
            "auto-shake should have elided the tool output before the second request"
        );
        assert!(
            bodies[1].contains("[shaken ~"),
            "the elided region should be replaced by a shaken placeholder"
        );
        let saved = fs::read_dir(&artifacts)?.count();
        assert!(saved > 0, "auto-shake must save a recoverable artifact");
    } else {
        assert!(
            bodies[1].contains(AUTO_SHAKE_MARKER),
            "auto-shake disabled: the tool output must survive"
        );
        assert!(
            !artifacts.exists(),
            "auto-shake disabled: no artifacts should be written"
        );
    }
    Ok(())
}

/// Same history shape as above, but the oversized output belongs to a
/// protected tool (`skills.read`). Auto-shake must leave it alone, and the
/// manual preview must not count it — otherwise `/shake` would promise savings
/// a shake cannot deliver. Mirrors oh-my-pi's `protectedTools`, which is
/// checked before elision in both the default and aggressive presets.
#[test_case::test_case(Some("skills"), "read"; "skill read")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_shake_never_elides_a_protected_tool_output(
    namespace: Option<&'static str>,
    tool_name: &'static str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = Box::pin(core_test_support::responses::start_mock_server()).await;
    let request_log = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("m1", "first"),
                ev_completed_with_input_tokens("r1", /*input_tokens*/ 70_000),
            ]),
            sse(vec![
                ev_assistant_message("m2", "second"),
                ev_completed_with_input_tokens("r2", /*input_tokens*/ 70_000),
            ]),
        ],
    )
    .await;

    let mut builder = auto_shake_codex()
        .with_config(move |config| config.model_context_window = Some(TEST_CONTEXT_WINDOW));
    let fixture = Box::pin(builder.build_with_auto_env(&server)).await?;
    Box::pin(
        fixture
            .codex
            .inject_response_items(protected_history(namespace, tool_name)?),
    )
    .await?;

    // The manual preview must report nothing to elide either.
    let preview = fixture.codex.preview_shake(ShakeMode::Elide).await?;
    assert_eq!(
        (preview.tool_outputs, preview.text_blocks),
        (0, 0),
        "a protected tool output must not be counted by the preview"
    );
    assert_eq!(
        preview.tokens_after, preview.tokens_before,
        "a preview that counts nothing must report no savings"
    );

    for message in ["first prompt", "second prompt"] {
        Box::pin(
            fixture
                .codex
                .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                    text: message.to_string(),
                    text_elements: Vec::new(),
                }])),
        )
        .await?;
        Box::pin(wait_for_event(&fixture.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        }))
        .await;
    }

    let bodies: Vec<String> = request_log
        .requests()
        .iter()
        .map(|request| request.body_json().to_string())
        .collect();
    assert_eq!(bodies.len(), 2, "auto-shake must not add a model request");
    for (index, body) in bodies.iter().enumerate() {
        assert!(
            body.contains(AUTO_SHAKE_MARKER),
            "request {index} must still carry the protected tool output"
        );
    }
    let artifacts = fixture
        .codex_home_path()
        .join("artifacts")
        .join(fixture.session_configured.thread_id.to_string());
    // A preview or a considered-but-skipped shake pass may still create the
    // (empty) per-thread artifact directory as a side effect of resolving its
    // canonical path; what must not happen is an actual artifact file.
    assert!(
        artifact_log_files(&artifacts).is_empty(),
        "nothing was elided, so no artifact should be written"
    );
    Ok(())
}

/// Regular (non-hidden) `.log` files directly under `dir`, or an empty `Vec`
/// if `dir` does not exist. Used instead of `Path::exists` because
/// `ArtifactStore::for_thread` may create the (empty) directory as a side
/// effect of canonicalizing its root, even when no shake ever saves anything
/// into it.
fn artifact_log_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .collect()
}

/// `oversized_history` with the tool call renamed to a protected tool. The
/// output carries no tool name of its own (that is how real history looks), so
/// protection has to resolve it through the call's `call_id`.
fn protected_history(namespace: Option<&str>, tool_name: &str) -> Result<Vec<ResponseItem>> {
    let mut call = json!({
        "type": "function_call",
        "id": "call-item",
        "call_id": "auto-shake-protected",
        "name": tool_name,
        "arguments": "{}"
    });
    if let Some(namespace) = namespace {
        call["namespace"] = json!(namespace);
    }
    Ok(vec![
        serde_json::from_value(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "load the protected thing"}]
        }))?,
        serde_json::from_value(call)?,
        serde_json::from_value(json!({
            "type": "function_call_output",
            "call_id": "auto-shake-protected",
            "output": format!("{AUTO_SHAKE_MARKER}\n").repeat(/*n*/ 8_000)
        }))?,
        serde_json::from_value(json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "tail context ".repeat(/*n*/ 6_000)}]
        }))?,
    ])
}

/// Old tool output eliminated by the plain automatic pass (`AUTO_PROTECT_TOKENS`
/// protect window). Byte sizes below are tuned so that, after removing this,
/// `ESCALATION_MID_MARKER`'s output is still inside the automatic 16_000-token
/// protect window (so the first pass must leave it alone) but outside the
/// escalated pass's smaller `MANUAL_PROTECT_TOKENS` window (so the escalated
/// pass elides it too). See `escalation_history` for the exact math.
const ESCALATION_OLD_MARKER: &str = "OLD_SHAKE_MARKER";

/// Mid-aged tool output that only the escalated (second, aggressive) pass
/// should elide.
const ESCALATION_MID_MARKER: &str = "MID_ESCALATION_MARKER";

/// Resolved context window for the escalation test. Deliberately smaller
/// than `TEST_CONTEXT_WINDOW`: `AUTO_PROTECT_TOKENS` (16_000) is an absolute
/// token count, not a share of the window, so a small window is what makes the
/// protected tail (plus `gpt-5.6-luna`'s recorded initial context) still clear
/// the 60% threshold (`25_200`) after the first pass while landing safely under
/// the 90% auto-compaction limit (`37_800`) after the escalated pass.
const ESCALATION_CONTEXT_WINDOW: i64 = 42_000;

/// A history shaped so that:
/// - The plain automatic pass (protect 16_000) elides `ESCALATION_OLD_MARKER`'s
///   output only (~36_125 tokens), because `ESCALATION_MID_MARKER`'s output
///   plus the tail sum to ~18_123 tokens after it, which is >= 16_000 tokens of
///   protected trailing window and so make the *old* output eligible in turn.
/// - `ESCALATION_MID_MARKER`'s output sits ~6_013 tokens from the end (just the
///   tail behind it), which is inside the automatic 16_000-token protect
///   window (untouched by the first pass) but outside the escalated pass's
///   4_000-token (`MANUAL_PROTECT_TOKENS`) window, so only the escalated pass
///   elides it.
/// - After the first pass, ~18_213 tokens remain (mid + tail + one
///   placeholder) — still above `ESCALATION_CONTEXT_WINDOW`'s 60% threshold
///   (14_400), so escalation must run.
/// - After the escalated pass, ~6_163 tokens remain (just the tail and two
///   placeholders) — comfortably under the ~90% auto-compaction limit
///   (21_600), so compaction must not fire.
fn escalation_history() -> Result<Vec<ResponseItem>> {
    Ok(vec![
        serde_json::from_value(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "run the big command, then a smaller one"}]
        }))?,
        serde_json::from_value(json!({
            "type": "function_call",
            "id": "call-old",
            "call_id": "escalation-old-exec",
            "name": "exec_command",
            "arguments": "{}"
        }))?,
        serde_json::from_value(json!({
            "type": "function_call_output",
            "call_id": "escalation-old-exec",
            "output": format!("{ESCALATION_OLD_MARKER}\n").repeat(/*n*/ 8_500)
        }))?,
        serde_json::from_value(json!({
            "type": "function_call",
            "id": "call-mid",
            "call_id": "escalation-mid-exec",
            "name": "exec_command",
            "arguments": "{}"
        }))?,
        serde_json::from_value(json!({
            "type": "function_call_output",
            "call_id": "escalation-mid-exec",
            "output": format!("{ESCALATION_MID_MARKER}\n").repeat(/*n*/ 2_200)
        }))?,
        serde_json::from_value(json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "tail context ".repeat(/*n*/ 1_850)}]
        }))?,
    ])
}

/// management-plane#988: when the plain automatic pass leaves the thread still
/// above the auto-shake threshold, one escalated pass (smaller
/// `MANUAL_PROTECT_TOKENS` protect window, halved `min_savings_tokens`) must
/// run before falling through to full auto-compaction. Exercises
/// `escalation_history`, tuned so a single pass cannot clear the threshold but
/// two passes together do, and compaction never fires.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_shake_escalates_when_the_first_pass_is_not_enough() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = Box::pin(core_test_support::responses::start_mock_server()).await;
    let request_log = mount_sse_sequence(
        &server,
        vec![sse(vec![
            ev_assistant_message("m1", "after escalation"),
            ev_completed_with_input_tokens("r1", /*input_tokens*/ 20_000),
        ])],
    )
    .await;

    let mut builder = auto_shake_codex().with_config(move |config| {
        config.model_context_window = Some(ESCALATION_CONTEXT_WINDOW);
        // gpt-5.6's built-in default is now an absolute 160,000-token
        // threshold, which would never fire against this test's small
        // window. Explicitly opt back into a percent threshold so the
        // two-pass escalation math against a 60% threshold holds.
        config.auto_shake.models.insert(
            "gpt-5.6".to_string(),
            codex_core::config::AutoShakeModelConfig {
                threshold: Some(codex_config::config_toml::AutoShakeThresholdToml::Percent(
                    60,
                )),
                min_elidable_percent: None,
            },
        );
    });
    let fixture = Box::pin(builder.build_with_auto_env(&server)).await?;
    Box::pin(fixture.codex.inject_response_items(escalation_history()?)).await?;

    // Unmeasured injected history already exceeds the 60% threshold (and the
    // 90% auto-compaction limit), so both shake passes must run back-to-back
    // before the first sampling request and prevent compaction from firing.
    Box::pin(
        fixture
            .codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "continue after big tool outputs".to_string(),
                text_elements: Vec::new(),
            }])),
    )
    .await?;
    Box::pin(wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::Warning(warning)
            if warning.message.starts_with("⛭ shake (auto):"))
    }))
    .await;
    Box::pin(wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::Warning(warning)
            if warning.message.starts_with("⛭ shake (auto, escalated):"))
    }))
    .await;
    Box::pin(wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    }))
    .await;

    let requests = request_log.requests();
    let bodies: Vec<String> = requests
        .iter()
        .map(|request| request.body_json().to_string())
        .collect();
    assert_eq!(
        bodies.len(),
        1,
        "two shake passes must not add a model request, and must not trigger compaction"
    );
    assert!(
        !bodies[0].contains(ESCALATION_OLD_MARKER),
        "the plain automatic pass should have elided the old tool output"
    );
    assert!(
        !bodies[0].contains(ESCALATION_MID_MARKER),
        "the escalated pass should have elided the mid tool output the plain pass left alone"
    );
    let shaken_placeholders = bodies[0].matches("[shaken ~").count();
    assert_eq!(
        shaken_placeholders, 2,
        "both elided regions (one per shake pass) should carry a shaken placeholder"
    );

    let artifacts = fixture
        .codex_home_path()
        .join("artifacts")
        .join(fixture.session_configured.thread_id.to_string());
    let saved = fs::read_dir(&artifacts)?.count();
    assert_eq!(
        saved, 2,
        "one artifact per shake pass (old tool output, then mid tool output)"
    );
    Ok(())
}

/// A large configured context window, well above gpt-5.6's old 272k default
/// window (e.g. Eric's 872k). 60% of this window (~523,200 tokens) is far
/// past the point where gpt-5.6's absolute 160,000-token default fires, which
/// is the whole point of the absolute default: it keeps the first shake at
/// the same point in a session regardless of window size.
const LARGE_CONTEXT_WINDOW: i64 = 872_000;

/// Just above gpt-5.6's absolute 160,000-token default, and far short of 60%
/// of `LARGE_CONTEXT_WINDOW` (~523,200 tokens).
const NEAR_ABSOLUTE_THRESHOLD_TOKENS: i64 = 170_000;

/// With a large configured context window, gpt-5.6's built-in absolute
/// 160,000-token default must fire at ~170k estimated input tokens, while a
/// 60% percent threshold (the old default shape) applied to the same window
/// would not — demonstrating why gpt-5.6 defaults to an absolute count
/// instead of a percent of a large window.
#[test_case::test_case(true, "openai"; "absolute default fires")]
#[test_case::test_case(false, "openai"; "sixty percent of the large window does not")]
#[test_case::test_case(true, "unknown-provider"; "unknown ttl keeps threshold firing")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absolute_threshold_fires_at_170k_where_sixty_percent_of_a_large_window_would_not(
    use_absolute_default: bool,
    provider_id: &'static str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = Box::pin(core_test_support::responses::start_mock_server()).await;
    let request_log = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("m1", "first"),
                ev_completed_with_input_tokens("r1", NEAR_ABSOLUTE_THRESHOLD_TOKENS),
            ]),
            sse(vec![
                ev_assistant_message("m2", "second"),
                ev_completed_with_input_tokens("r2", NEAR_ABSOLUTE_THRESHOLD_TOKENS),
            ]),
        ],
    )
    .await;

    let mut builder = auto_shake_codex().with_config(move |config| {
        config.model_context_window = Some(LARGE_CONTEXT_WINDOW);
        config.model_provider_id = provider_id.to_string();
        if !use_absolute_default {
            // Override to the old percent-of-window shape, to show it
            // would not have fired at the same token count.
            config.auto_shake.models.insert(
                "gpt-5.6".to_string(),
                codex_core::config::AutoShakeModelConfig {
                    threshold: Some(codex_config::config_toml::AutoShakeThresholdToml::Percent(
                        60,
                    )),
                    min_elidable_percent: None,
                },
            );
        }
    });
    let fixture = Box::pin(builder.build_with_auto_env(&server)).await?;
    Box::pin(fixture.codex.inject_response_items(oversized_history()?)).await?;

    for message in ["first prompt", "second prompt"] {
        Box::pin(
            fixture
                .codex
                .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                    text: message.to_string(),
                    text_elements: Vec::new(),
                }])),
        )
        .await?;
        if use_absolute_default && message == "second prompt" {
            Box::pin(wait_for_event(&fixture.codex, |event| {
                matches!(event, EventMsg::Warning(warning)
                    if warning.message.starts_with("⛭ shake (auto):"))
            }))
            .await;
        }
        Box::pin(wait_for_event(&fixture.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        }))
        .await;
    }

    let bodies: Vec<String> = request_log
        .requests()
        .iter()
        .map(|request| request.body_json().to_string())
        .collect();
    assert_eq!(bodies.len(), 2, "auto-shake must not add a model request");
    if use_absolute_default {
        assert!(
            !bodies[1].contains(AUTO_SHAKE_MARKER),
            "the absolute 160k default should have fired at 170k estimated tokens"
        );
    } else {
        assert!(
            bodies[1].contains(AUTO_SHAKE_MARKER),
            "60% of an 872k window (~523k) should not fire at 170k estimated tokens"
        );
    }
    Ok(())
}

/// Which cold-resume configuration a `cold_resume_shakes_when_the_prompt_cache_has_expired`
/// case runs under.
#[derive(Clone, Copy)]
enum ColdResumeCase {
    /// `cache_ttl = 0`: any gap between turns counts as an expired prompt
    /// cache, so the trigger fires on the second turn. Simulates the idle gap
    /// without sleeping.
    Expired,
    /// Built-in TTL (an hour for `openai`, five minutes otherwise). The two
    /// turns run back-to-back, so the cache is still warm and nothing fires.
    Warm,
    /// An unrecognized provider has no built-in TTL, so cold-resume shaking is
    /// skipped while the ordinary threshold path remains available.
    UnknownTtl,
    /// `cold_resume = false` with an expired TTL: the operator turned off just
    /// this trigger, so nothing fires even though the cache is cold.
    Disabled,
}

/// management-plane#989: a thread that has sat idle longer than its provider's
/// prompt-cache TTL shakes on the next turn regardless of how full its context
/// is. The shake is free there — the next request rebuilds the whole prompt
/// uncached either way — so the only remaining condition is that there is
/// enough to elide.
///
/// The idle gap is simulated with `cache_ttl = 0` rather than by sleeping: the
/// clock behind the trigger is `Session`'s monotonic
/// `prompt_cache_clock`, which a test cannot advance, but a zero TTL makes
/// every real gap count as expired and exercises the identical code path.
///
/// Reported usage is 20,000 tokens against a 100,000-token window, far below
/// both gpt-5.6's absolute 160,000-token default and any percent threshold, so
/// only the cold-resume trigger can explain a shake here.
#[test_case::test_case(ColdResumeCase::Expired; "cache expired")]
#[test_case::test_case(ColdResumeCase::Warm; "cache still warm")]
#[test_case::test_case(ColdResumeCase::UnknownTtl; "unknown provider ttl")]
#[test_case::test_case(ColdResumeCase::Disabled; "cold resume disabled")]
#[tokio::test(flavor = "current_thread")]
async fn cold_resume_shakes_when_the_prompt_cache_has_expired(case: ColdResumeCase) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = Box::pin(core_test_support::responses::start_mock_server()).await;
    let request_log = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("m1", "first"),
                ev_completed_with_input_tokens("r1", /*input_tokens*/ 20_000),
            ]),
            sse(vec![
                ev_assistant_message("m2", "second"),
                ev_completed_with_input_tokens("r2", /*input_tokens*/ 20_000),
            ]),
        ],
    )
    .await;

    let mut builder = auto_shake_codex().with_config(move |config| {
        config.model_context_window = Some(TEST_CONTEXT_WINDOW);
        config
            .features
            .enable(Feature::Sqlite)
            .expect("test config should allow SQLite");
        match case {
            ColdResumeCase::Expired => {
                config.auto_shake.cache_ttl =
                    Some(codex_config::config_toml::AutoShakeDurationToml(0));
            }
            ColdResumeCase::Warm => {}
            ColdResumeCase::UnknownTtl => {
                config.model_provider_id = "unknown-provider".to_string();
            }
            ColdResumeCase::Disabled => {
                config.auto_shake.cache_ttl =
                    Some(codex_config::config_toml::AutoShakeDurationToml(0));
                config.auto_shake.cold_resume = Some(false);
            }
        }
    });
    let fixture = Box::pin(builder.build_with_auto_env(&server)).await?;
    Box::pin(fixture.codex.inject_response_items(oversized_history()?)).await?;

    let state_db = fixture.codex.state_db().expect("SQLite state DB enabled");
    let log_layer = codex_state::log_db::start(
        state_db.clone(),
        Arc::new(codex_feedback::CodexFeedback::new()),
    );
    let subscriber = tracing_subscriber::registry().with(log_layer.clone());
    let _default = tracing::subscriber::set_default(subscriber);

    for message in ["first prompt", "second prompt"] {
        Box::pin(
            fixture
                .codex
                .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                    text: message.to_string(),
                    text_elements: Vec::new(),
                }])),
        )
        .await?;
        if matches!(case, ColdResumeCase::Expired) && message == "second prompt" {
            // Its own marker, distinct from the plain automatic and escalated
            // passes, so a benchmark can attribute the shake to this trigger.
            Box::pin(wait_for_event(&fixture.codex, |event| {
                matches!(event, EventMsg::Warning(warning)
                    if warning.message.starts_with("⛭ shake (auto, cold resume):"))
            }))
            .await;
        }
        Box::pin(wait_for_event(&fixture.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        }))
        .await;
    }

    log_layer.flush().await;
    let rows = state_db
        .query_logs(&LogQuery {
            thread_ids: vec![fixture.session_configured.thread_id.to_string()],
            descending: false,
            ..LogQuery::default()
        })
        .await?;
    drop(_default);

    if matches!(case, ColdResumeCase::Expired) {
        let sampling = rows
            .iter()
            .find(|row| {
                row.target == "codex_core::sampling_request_started"
                    && row
                        .message
                        .as_deref()
                        .is_some_and(|message| message.contains("sampling request started"))
            })
            .expect("sampling-start metadata should be persisted");
        let sampling_message = sampling.message.as_deref().unwrap_or_default();
        for field in [
            "thread_id=",
            "turn_id=",
            "model=gpt-5.6-luna",
            "provider_id=openai",
            "cache_ttl_secs=0",
            "cache_ttl_source=\"global_override\"",
        ] {
            assert!(
                sampling_message.contains(field),
                "sampling metadata missing {field:?}: {sampling_message}"
            );
        }

        let shake = rows
            .iter()
            .find(|row| {
                row.target == "codex_core::shake"
                    && row
                        .message
                        .as_deref()
                        .is_some_and(|message| message.contains("[shake]"))
            })
            .expect("shake metadata should be persisted");
        let shake_message = shake.message.as_deref().unwrap_or_default();
        for field in [
            "thread_id=",
            "turn_id=",
            "model=gpt-5.6-luna",
            "provider_id=openai",
            "cache_ttl_secs=0",
            "cache_ttl_source=\"global_override\"",
        ] {
            assert!(
                shake_message.contains(field),
                "shake metadata missing {field:?}: {shake_message}"
            );
        }

        let cold_resume_shakes = rows
            .iter()
            .filter(|row| {
                row.target == "codex_core::shake"
                    && row
                        .message
                        .as_deref()
                        .is_some_and(|message| message.contains("automatic_cold_resume"))
            })
            .count();
        assert_eq!(
            cold_resume_shakes, 1,
            "one idle window must produce one cold-resume shake event"
        );
    } else if matches!(case, ColdResumeCase::UnknownTtl) {
        assert!(
            rows.iter().all(|row| row.target != "codex_core::shake"),
            "unknown provider TTL must skip cold-resume shaking"
        );
    }

    let bodies: Vec<String> = request_log
        .requests()
        .iter()
        .map(|request| request.body_json().to_string())
        .collect();
    assert_eq!(
        bodies.len(),
        2,
        "a cold-resume shake must not add a model request, and must not trigger compaction"
    );
    assert!(
        bodies[0].contains(AUTO_SHAKE_MARKER),
        "nothing has been idle yet on the first turn, so it carries the full tool output"
    );
    match case {
        ColdResumeCase::Expired => {
            assert!(
                !bodies[1].contains(AUTO_SHAKE_MARKER),
                "an expired prompt cache should have shaken before the second request"
            );
            assert!(
                bodies[1].contains("[shaken ~"),
                "the elided region should be replaced by a shaken placeholder"
            );
            let artifacts = fixture
                .codex_home_path()
                .join("artifacts")
                .join(fixture.session_configured.thread_id.to_string());
            assert_eq!(
                artifact_log_files(&artifacts).len(),
                1,
                "exactly one cold-resume pass should have run, saving one artifact"
            );
        }
        ColdResumeCase::Warm | ColdResumeCase::UnknownTtl | ColdResumeCase::Disabled => {
            assert!(
                bodies[1].contains(AUTO_SHAKE_MARKER),
                "no cold-resume shake was due, so the tool output must survive"
            );
        }
    }
    Ok(())
}

/// Which stored last-activity a
/// `cold_resume_shakes_on_the_first_turn_after_resuming_a_stale_thread` case
/// simulates, relative to `CACHE_TTL_SECS` below.
#[derive(Clone, Copy)]
enum ResumeColdResumeCase {
    /// The rollout file's mtime is backdated past the TTL: the stored thread
    /// looks like it last talked to the model well before the process
    /// restarted, so the very first turn after resume should cold-resume shake.
    Expired,
    /// The rollout file's mtime is left recent (within the TTL): the resumed
    /// thread looks freshly active, so nothing should fire.
    Recent,
}

const RESUME_CACHE_TTL_SECS: i64 = 60;

/// management-plane#989 follow-up: closing the "known limitation" that the
/// cold-resume trigger only covered a live session left idle, and missed the
/// case it most needed to cover — a process restart. `Session::new` now seeds
/// `prompt_cache_clock` from `ResumedHistory::last_activity_at`, which for a
/// thread resumed by rollout path through the local file-backed thread store
/// falls back to the rollout file's mtime as `StoredThread::updated_at` (see
/// `codex-rs/thread-store/src/local/read_thread.rs`,
/// `stored_thread_from_meta_line`) whenever no SQLite metadata row overrides
/// it, which is the case here. Backdating the rollout file's mtime before
/// resuming is therefore a faithful, sleep-free way to simulate a thread that
/// last talked to the model longer ago than the configured TTL.
///
/// Reported usage is 20,000 tokens against a 100,000-token window, so only the
/// cold-resume trigger can explain a shake on this first turn.
#[test_case::test_case(ResumeColdResumeCase::Expired; "stored last-activity older than the ttl")]
#[test_case::test_case(ResumeColdResumeCase::Recent; "stored last-activity within the ttl")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_resume_shakes_on_the_first_turn_after_resuming_a_stale_thread(
    case: ResumeColdResumeCase,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = Box::pin(core_test_support::responses::start_mock_server()).await;
    let request_log = mount_sse_sequence(
        &server,
        vec![sse(vec![
            ev_assistant_message("m1", "resumed reply"),
            ev_completed_with_input_tokens("r1", /*input_tokens*/ 20_000),
        ])],
    )
    .await;

    let home = Arc::new(TempDir::new()?);
    let configure = |config: &mut codex_core::config::Config| {
        config.model_context_window = Some(TEST_CONTEXT_WINDOW);
        config.auto_shake.cache_ttl = Some(codex_config::config_toml::AutoShakeDurationToml(
            RESUME_CACHE_TTL_SECS,
        ));
    };

    let mut first_builder = auto_shake_codex()
        .with_home(Arc::clone(&home))
        .with_config(configure);
    let fixture = Box::pin(first_builder.build_with_auto_env(&server)).await?;
    Box::pin(fixture.codex.inject_response_items(oversized_history()?)).await?;
    let rollout_path = fixture.codex.rollout_path().context("rollout path")?;
    fixture.codex.shutdown_and_wait().await?;

    let backdate_by = match case {
        // Comfortably past the TTL.
        ResumeColdResumeCase::Expired => Duration::from_secs(RESUME_CACHE_TTL_SECS as u64 + 120),
        // Comfortably within it.
        ResumeColdResumeCase::Recent => Duration::from_secs(5),
    };
    let backdated = SystemTime::now() - backdate_by;
    OpenOptions::new()
        .write(true)
        .open(&rollout_path)?
        .set_times(FileTimes::new().set_modified(backdated))?;

    let mut second_builder = auto_shake_codex()
        .with_home(Arc::clone(&home))
        .with_config(configure);
    let resumed = Box::pin(second_builder.resume(&server, Arc::clone(&home), rollout_path)).await?;

    Box::pin(
        resumed
            .codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "resumed prompt".to_string(),
                text_elements: Vec::new(),
            }])),
    )
    .await?;
    if matches!(case, ResumeColdResumeCase::Expired) {
        // Its own marker, distinct from the plain automatic and escalated
        // passes, so a benchmark can attribute the shake to this trigger.
        Box::pin(wait_for_event(&resumed.codex, |event| {
            matches!(event, EventMsg::Warning(warning)
                if warning.message.starts_with("⛭ shake (auto, cold resume):"))
        }))
        .await;
    }
    Box::pin(wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    }))
    .await;

    let bodies: Vec<String> = request_log
        .requests()
        .iter()
        .map(|request| request.body_json().to_string())
        .collect();
    assert_eq!(
        bodies.len(),
        1,
        "a cold-resume shake must not add a model request, and must not trigger compaction"
    );
    match case {
        ResumeColdResumeCase::Expired => {
            assert!(
                !bodies[0].contains(AUTO_SHAKE_MARKER),
                "a thread resumed well past its ttl should shake on its first turn"
            );
            assert!(
                bodies[0].contains("[shaken ~"),
                "the elided region should be replaced by a shaken placeholder"
            );
        }
        ResumeColdResumeCase::Recent => {
            assert!(
                bodies[0].contains(AUTO_SHAKE_MARKER),
                "a thread resumed well within its ttl has no cold-resume shake due"
            );
        }
    }
    Ok(())
}
