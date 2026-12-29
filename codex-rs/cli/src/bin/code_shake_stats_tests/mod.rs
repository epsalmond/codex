use super::*;
use codex_state::LogEntry;
use codex_state::SqliteConfig;
use codex_state::StateRuntime;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

fn row(id: i64, target: &str, message: &str, thread_id: &str) -> LogRow {
    LogRow {
        id,
        ts: id,
        ts_nanos: 0,
        level: "INFO".to_string(),
        target: target.to_string(),
        message: Some(message.to_string()),
        thread_id: Some(thread_id.to_string()),
        process_uuid: None,
        file: None,
        line: None,
    }
}

#[test]
fn report_separates_observed_reduction_rewrite_burn_and_estimate() {
    let rows = vec![
        row(1, SHAKE_TARGET, "[shake] tokens_freed=100", "thread-1"),
        row(
            2,
            "codex_otel",
            "codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=100 codex.turn.token_usage.total_tokens=90",
            "thread-1",
        ),
        row(
            3,
            "codex_otel",
            "codex.turn.token_usage.input_tokens=120 codex.turn.token_usage.cached_input_tokens=100 codex.turn.token_usage.non_cached_input_tokens=20 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=130",
            "thread-1",
        ),
    ];
    let report = build_report(&rows, 0, 2);
    assert_eq!(report.totals.shakes, 1);
    assert_eq!(report.totals.tokens_freed, 100);
    assert_eq!(report.totals.cache_rewrite_burn_tokens, 100);
    assert_eq!(report.totals.cache_read_tokens, 120);
    assert_eq!(report.totals.observed_total_tokens, 220);
    assert_eq!(report.totals.quota_usage_tokens, 220);
    assert_eq!(report.totals.likely_saved_tokens, 180);
    assert_eq!(report.totals.following_prompts_observed, 2);
}

#[test]
fn report_does_not_cross_threads() {
    let rows = vec![
        row(1, SHAKE_TARGET, "[shake] tokens_freed=100", "thread-1"),
        row(
            2,
            "codex_otel",
            "codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=40 codex.turn.token_usage.non_cached_input_tokens=40 codex.turn.token_usage.cache_write_input_tokens=40 codex.turn.token_usage.total_tokens=90",
            "thread-2",
        ),
    ];
    let report = build_report(&rows, 0, 3);
    assert_eq!(report.totals.cache_rewrite_requests, 0);
    assert_eq!(report.totals.following_prompts_observed, 0);
}

#[test]
fn report_joins_threadless_usage_by_trace_thread_id() {
    let rows = [
        row(
            1,
            SHAKE_TARGET,
            "session_loop{thread.id=thread-1}:turn{model=gpt-5.6-luna turn.id=turn-1}: [shake] trigger=automatic tokens_freed=100",
            "thread-1",
        ),
        row(
            2,
            "codex_otel.agent_communication",
            "session_loop{thread.id=thread-1}:turn{model=gpt-5.6-luna turn.id=turn-2}: codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=90",
            "thread-1",
        ),
    ];
    let mut threadless_row = rows[1].clone();
    threadless_row.thread_id = None;
    let report = build_report(&[rows[0].clone(), threadless_row], 0, 1);
    assert_eq!(report.totals.following_prompts_observed, 1);
    assert_eq!(report.totals.cache_read_tokens, 20);
    assert_eq!(report.totals.likely_saved_tokens, 80);
    assert_eq!(report.models[0].model, "gpt-5.6-luna");
}

#[test]
fn report_does_not_double_count_followups_between_shakes() {
    let rows = vec![
        row(1, SHAKE_TARGET, "[shake] tokens_freed=100", "thread-1"),
        row(
            2,
            "codex_otel",
            "codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=90",
            "thread-1",
        ),
        row(3, SHAKE_TARGET, "[shake] tokens_freed=50", "thread-1"),
        row(
            4,
            "codex_otel",
            "codex.turn.token_usage.input_tokens=40 codex.turn.token_usage.cached_input_tokens=10 codex.turn.token_usage.non_cached_input_tokens=30 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=45",
            "thread-1",
        ),
    ];
    let report = build_report(&rows, 0, 3);
    assert_eq!(report.totals.following_prompts_observed, 2);
    assert_eq!(report.totals.likely_saved_tokens, 120);
    assert_eq!(report.totals.net_estimated_tokens, 30);
}

fn cache_row(id: i64, ts: i64, message: &str, target: &str, thread_id: &str) -> LogRow {
    let mut row = row(id, target, message, thread_id);
    row.ts = ts;
    row
}

fn metadata_message(extra: &str) -> String {
    format!(
        "model=gpt-5.6-luna provider_id=openai cache_ttl_secs=3600 cache_ttl_source=builtin_openai tokens_freed=100 trigger=automatic [shake] {extra}"
    )
}

#[test]
fn report_classifies_warm_and_likely_expired_with_incremental_economics() {
    let warm_shake = cache_row(
        10,
        100,
        &metadata_message("warm"),
        SHAKE_TARGET,
        "thread-warm",
    );
    let expired_shake = cache_row(
        20,
        4_000,
        &metadata_message("expired"),
        SHAKE_TARGET,
        "thread-expired",
    );
    let warm_sampling = cache_row(
        9,
        0,
        "model=gpt-5.6-luna provider_id=openai",
        cache::SAMPLING_TARGET,
        "thread-warm",
    );
    let expired_sampling = cache_row(
        19,
        0,
        "model=gpt-5.6-luna provider_id=openai",
        cache::SAMPLING_TARGET,
        "thread-expired",
    );
    let warm_usage = cache_row(
        11,
        101,
        "model=gpt-5.6-luna codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=60 codex.turn.token_usage.total_tokens=90",
        "codex_otel",
        "thread-warm",
    );
    let expired_usage = cache_row(
        21,
        4_001,
        "model=gpt-5.6-luna codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=60 codex.turn.token_usage.total_tokens=90",
        "codex_otel",
        "thread-expired",
    );
    let rows = vec![warm_shake, expired_shake, warm_usage, expired_usage];
    let sampling = HashMap::from([(10, Some(warm_sampling)), (20, Some(expired_sampling))]);
    let report = build_report_with_sampling(&rows, &sampling, 0, 1);

    assert_eq!(report.totals.cache_state_counts.warm, 1);
    assert_eq!(report.totals.cache_state_counts.likely_expired, 1);
    assert_eq!(report.totals.cache_state_counts.unknown, 0);
    assert_eq!(report.totals.incremental_cache_rewrite_tokens, 60);
    assert_eq!(report.totals.net_estimated_tokens, 100);
    assert_eq!(report.shakes[0].measured_idle_secs, Some(100.0));
    assert_eq!(
        report.shakes[0].evidence_source.as_deref(),
        Some("historical_timestamp")
    );
    assert_eq!(report.shakes[1].incremental_cache_rewrite_tokens, 0);
    assert_eq!(report.shakes[1].net_estimated_tokens, 80);

    let json = serde_json::to_value(&report).expect("serialize report");
    assert_eq!(json["totals"]["cache_state_counts"]["warm"], 1);
    assert_eq!(json["shakes"][0]["cache_ttl_source"], "builtin_openai");
    assert_eq!(
        json["shakes"][0]["evidence_confidence"],
        "lower_than_runtime_clock"
    );
}

#[test]
fn report_marks_missing_and_negative_sampling_evidence_provisional() {
    let missing_sampling_shake = cache_row(
        10,
        100,
        &metadata_message("missing"),
        SHAKE_TARGET,
        "thread-missing",
    );
    let negative_shake = cache_row(
        20,
        90,
        &metadata_message("negative"),
        SHAKE_TARGET,
        "thread-negative",
    );
    let negative_sampling = cache_row(
        19,
        100,
        "model=gpt-5.6-luna provider_id=openai",
        cache::SAMPLING_TARGET,
        "thread-negative",
    );
    let report = build_report_with_sampling(
        &[missing_sampling_shake, negative_shake],
        &HashMap::from([(20, Some(negative_sampling))]),
        0,
        0,
    );

    assert_eq!(report.totals.cache_state_counts.unknown, 2);
    assert_eq!(report.totals.provisional_estimates, 2);
    assert_eq!(
        report.shakes[0].unknown_reason.as_deref(),
        Some("missing_sampling_evidence")
    );
    assert_eq!(
        report.shakes[1].unknown_reason.as_deref(),
        Some("negative_elapsed")
    );
    assert_eq!(report.shakes[1].previous_sampling_timestamp.is_some(), true);
    assert_eq!(report.shakes[0].incremental_cache_rewrite_tokens, 0);
}

#[tokio::test]
async fn database_seed_outside_window_is_excluded_from_usage_totals() {
    let codex_home = TempDir::new().expect("create test home");
    let runtime = StateRuntime::init(
        SqliteConfig::new_for_testing(codex_home.path().abs()),
        "code-shake-stats-test".to_string(),
    )
    .await
    .expect("initialize test runtime");
    // Use recent timestamps so StateRuntime's startup 10-day log-retention sweep
    // does not prune the test rows before the follow-up seed query runs.
    let shake_ts = Utc::now().timestamp();
    let window_start_ts = shake_ts - 100;
    let seed_ts = shake_ts - 200;
    runtime
        .insert_logs(&[
            LogEntry {
                ts: seed_ts,
                ts_nanos: 999,
                level: "INFO".to_string(),
                target: cache::SAMPLING_TARGET.to_string(),
                message: Some(
                    "model=gpt-5.6-luna provider_id=openai codex.turn.token_usage.input_tokens=999 codex.turn.token_usage.cached_input_tokens=999 codex.turn.token_usage.non_cached_input_tokens=0 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=999".to_string(),
                ),
                feedback_log_body: Some(
                    "model=gpt-5.6-luna provider_id=openai codex.turn.token_usage.input_tokens=999 codex.turn.token_usage.cached_input_tokens=999 codex.turn.token_usage.non_cached_input_tokens=0 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=999".to_string(),
                ),
                thread_id: Some("thread-1".to_string()),
                process_uuid: None,
                file: None,
                line: None,
                module_path: None,
            },
            LogEntry {
                ts: shake_ts,
                ts_nanos: 1,
                level: "INFO".to_string(),
                target: SHAKE_TARGET.to_string(),
                message: Some(metadata_message("database")),
                feedback_log_body: Some(metadata_message("database")),
                thread_id: Some("thread-1".to_string()),
                process_uuid: None,
                file: None,
                line: None,
                module_path: None,
            },
        ])
        .await
        .expect("insert test logs");

    let report_rows = runtime
        .query_logs(&LogQuery {
            from_ts: Some(window_start_ts),
            ..LogQuery::default()
        })
        .await
        .expect("query report rows");
    assert_eq!(report_rows.len(), 1);
    let shake = &report_rows[0];
    let sampling = runtime
        .query_logs(&LogQuery {
            thread_ids: vec!["thread-1".to_string()],
            before_id: Some(shake.id),
            target: Some(cache::SAMPLING_TARGET.to_string()),
            limit: Some(1),
            descending: true,
            ..LogQuery::default()
        })
        .await
        .expect("query seed row")
        .into_iter()
        .next();
    let sampling_rows = HashMap::from([(shake.id, sampling)]);
    let report = build_report_with_sampling(&report_rows, &sampling_rows, window_start_ts, 1);

    assert_eq!(report.totals.cache_state_counts.warm, 1);
    assert_eq!(report.totals.cache_read_tokens, 0);
    assert_eq!(report.totals.observed_total_tokens, 0);
    assert_eq!(report.totals.quota_usage_tokens, 0);
    assert_eq!(report.shakes[0].previous_sampling_timestamp.is_some(), true);
}

#[test]
fn human_report_snapshot_covers_cache_state_summary() {
    let report = build_report(&[], 0, 3);
    insta::assert_snapshot!(
        render_report(&report, false),
        @"
    Shake stats since 1970-01-01T00:00:00+00:00
      shakes: 0
      tokens shaken out: 0
      cache reads: 0 tokens
      cache rewrite burn proxy: 0 tokens across 0 observed following prompts
      observed token usage: 0 total tokens
      subscription quota counter: unavailable (no independent provider-reported quota counter)
      likely saved in following prompts: 0 tokens across 0 prompts
      net estimated input impact: 0 tokens
      incremental rewrite estimate: 0 tokens
      cache states: warm=0 likely_expired=0 unknown=0

    By model

    Shakes by turn

      note: Cache reads and total tokens are observed token telemetry across turns in the window; no independent provider-reported subscription-quota counter is available, so legacy JSON quota_usage_tokens fields report observed total tokens rather than plan quota consumption. Rewrite burn is a raw proxy for the first uncached follow-up input, not necessarily a provider cache-write charge. Incremental rewrite is zero when the cache is likely expired and otherwise uses that proxy; net is saved-input proxy minus incremental rewrite, an estimate rather than confirmed quota savings. Historical timestamp evidence has lower confidence than runtime clock evidence. Unknown-derived estimates are provisional, and no cache state guarantees a provider cache hit.
    "
    );
}

#[test]
fn human_report_snapshot_covers_classified_and_provisional_shakes() {
    let warm_shake = cache_row(
        10,
        100,
        &metadata_message("warm"),
        SHAKE_TARGET,
        "thread-warm",
    );
    let unknown_shake = cache_row(
        20,
        200,
        "model=gpt-5.6-luna trigger=automatic [shake] tokens_freed=50",
        SHAKE_TARGET,
        "thread-unknown",
    );
    let sampling = cache_row(
        9,
        0,
        "model=gpt-5.6-luna provider_id=openai",
        cache::SAMPLING_TARGET,
        "thread-warm",
    );
    let usage = cache_row(
        11,
        101,
        "model=gpt-5.6-luna codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=60 codex.turn.token_usage.total_tokens=90",
        "codex_otel",
        "thread-warm",
    );
    let unknown_usage = cache_row(
        21,
        201,
        "model=gpt-5.6-luna codex.turn.token_usage.input_tokens=40 codex.turn.token_usage.cached_input_tokens=10 codex.turn.token_usage.non_cached_input_tokens=30 codex.turn.token_usage.cache_write_input_tokens=30 codex.turn.token_usage.total_tokens=45",
        "codex_otel",
        "thread-unknown",
    );
    let report = build_report_with_sampling(
        &[warm_shake, unknown_shake, usage, unknown_usage],
        &HashMap::from([(10, Some(sampling))]),
        0,
        1,
    );
    assert_eq!(report.shakes[1].incremental_cache_rewrite_tokens, 30);
    assert_eq!(report.shakes[1].net_estimated_tokens, 10);
    assert!(report.shakes[1].estimate_provisional);
    assert_eq!(report.totals.incremental_cache_rewrite_tokens, 90);
    assert_eq!(report.totals.net_estimated_tokens, 30);
    assert_eq!(report.totals.provisional_estimates, 1);
    insta::assert_snapshot!(render_report(&report, false));
}

#[test]
fn report_attributes_two_models_and_providers_distinct_from_observed_usage() {
    let openai_sampling = cache_row(
        9,
        0,
        "model=gpt-5.6-luna provider_id=openai",
        cache::SAMPLING_TARGET,
        "thread-openai",
    );
    let openai_shake = cache_row(
        10,
        100,
        "model=gpt-5.6-luna provider_id=openai cache_ttl_secs=3600 cache_ttl_source=builtin_openai turn_id=turn-openai-1 trigger=automatic tokens_freed=100 [shake]",
        SHAKE_TARGET,
        "thread-openai",
    );
    let openai_followup = cache_row(
        11,
        101,
        "model=gpt-5.6-luna codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=60 codex.turn.token_usage.total_tokens=90",
        "codex_otel",
        "thread-openai",
    );
    let openai_beyond_window = cache_row(
        12,
        102,
        "model=gpt-5.6-luna codex.turn.token_usage.input_tokens=150 codex.turn.token_usage.cached_input_tokens=100 codex.turn.token_usage.non_cached_input_tokens=50 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=200",
        "codex_otel",
        "thread-openai",
    );
    let anthropic_sampling = cache_row(
        19,
        0,
        "model=claude-sonnet-4-5 provider_id=anthropic",
        cache::SAMPLING_TARGET,
        "thread-anthropic",
    );
    let anthropic_shake = cache_row(
        20,
        400,
        "model=claude-sonnet-4-5 provider_id=anthropic cache_ttl_secs=300 cache_ttl_source=provider_override turn_id=turn-anthropic-1 trigger=manual tokens_freed=75 [shake]",
        SHAKE_TARGET,
        "thread-anthropic",
    );
    let anthropic_followup = cache_row(
        21,
        401,
        "model=claude-sonnet-4-5 codex.turn.token_usage.input_tokens=90 codex.turn.token_usage.cached_input_tokens=15 codex.turn.token_usage.non_cached_input_tokens=75 codex.turn.token_usage.cache_write_input_tokens=75 codex.turn.token_usage.total_tokens=110",
        "codex_otel",
        "thread-anthropic",
    );
    let anthropic_unshaken_thread_usage = cache_row(
        30,
        500,
        "model=claude-sonnet-4-5 codex.turn.token_usage.input_tokens=300 codex.turn.token_usage.cached_input_tokens=250 codex.turn.token_usage.non_cached_input_tokens=50 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=350",
        "codex_otel",
        "thread-no-shake",
    );

    let report = build_report_with_sampling(
        &[
            openai_shake,
            openai_followup,
            openai_beyond_window,
            anthropic_shake,
            anthropic_followup,
            anthropic_unshaken_thread_usage,
        ],
        &HashMap::from([(10, Some(openai_sampling)), (20, Some(anthropic_sampling))]),
        0,
        1,
    );

    // Totals keep all observed turn usage distinct from Shake-attributed follow-up estimates.
    assert_eq!(report.totals.shakes, 2);
    assert_eq!(report.totals.following_prompts_observed, 2);
    assert_eq!(report.totals.cache_read_tokens, 385);
    assert_eq!(report.totals.observed_total_tokens, 750);
    assert_eq!(report.totals.quota_usage_tokens, 750);
    assert_eq!(report.totals.cache_rewrite_burn_tokens, 135);
    assert_eq!(report.totals.incremental_cache_rewrite_tokens, 60);
    assert_eq!(report.totals.likely_saved_tokens, 155);
    assert_eq!(report.totals.net_estimated_tokens, 95);

    // Models are sorted alphabetically by BTreeMap.
    assert_eq!(report.models.len(), 2);
    let claude = &report.models[0];
    assert_eq!(claude.model, "claude-sonnet-4-5");
    assert_eq!(claude.shakes, 1);
    assert_eq!(claude.following_prompts_observed, 1);
    assert_eq!(claude.cache_read_tokens, 265);
    assert_eq!(claude.observed_total_tokens, 460);
    assert_eq!(claude.quota_usage_tokens, 460);
    assert_eq!(claude.cache_rewrite_burn_tokens, 75);
    assert_eq!(claude.incremental_cache_rewrite_tokens, 0);
    assert_eq!(claude.likely_saved_tokens, 75);
    assert_eq!(claude.net_estimated_tokens, 75);
    assert_eq!(claude.cache_state_counts.likely_expired, 1);

    let gpt = &report.models[1];
    assert_eq!(gpt.model, "gpt-5.6-luna");
    assert_eq!(gpt.shakes, 1);
    assert_eq!(gpt.following_prompts_observed, 1);
    assert_eq!(gpt.cache_read_tokens, 120);
    assert_eq!(gpt.observed_total_tokens, 290);
    assert_eq!(gpt.quota_usage_tokens, 290);
    assert_eq!(gpt.cache_rewrite_burn_tokens, 60);
    assert_eq!(gpt.incremental_cache_rewrite_tokens, 60);
    assert_eq!(gpt.likely_saved_tokens, 80);
    assert_eq!(gpt.net_estimated_tokens, 20);
    assert_eq!(gpt.cache_state_counts.warm, 1);

    // Per-Shake observed totals only cover the attributed follow-up prompts, not unrelated turns.
    assert_eq!(report.shakes[0].provider_id.as_deref(), Some("openai"));
    assert_eq!(report.shakes[0].observed_total_tokens, 90);
    assert_eq!(report.shakes[0].quota_usage_tokens, 90);
    assert_eq!(report.shakes[1].provider_id.as_deref(), Some("anthropic"));
    assert_eq!(report.shakes[1].observed_total_tokens, 110);
    assert_eq!(report.shakes[1].quota_usage_tokens, 110);

    // JSON preserves legacy quota_usage_tokens fields while clarifying semantics.
    let json = serde_json::to_value(&report).expect("serialize multi-model report");
    assert_eq!(
        json["subscription_quota"]["independent_counter_available"],
        false
    );
    assert_eq!(json["subscription_quota"]["source"], "unavailable");
    assert_eq!(
        json["subscription_quota"]["legacy_quota_usage_tokens_semantics"],
        "observed_total_tokens"
    );
    assert_eq!(json["totals"]["observed_total_tokens"], 750);
    assert_eq!(json["totals"]["quota_usage_tokens"], 750);
    assert_eq!(json["models"][0]["observed_total_tokens"], 460);
    assert_eq!(json["models"][0]["quota_usage_tokens"], 460);
    assert_eq!(json["shakes"][0]["observed_total_tokens"], 90);
    assert_eq!(json["shakes"][0]["quota_usage_tokens"], 90);

    let human = render_report(&report, false);
    assert!(!human.contains("observed quota usage"));
    assert!(human.contains("observed token usage: 750 total tokens"));
    assert!(human.contains(
        "subscription quota counter: unavailable (no independent provider-reported quota counter)"
    ));
}

#[test]
fn report_handles_model_change_between_shakes_in_same_thread() {
    let first_sampling = cache_row(
        1,
        0,
        "model=gpt-5.6-luna provider_id=openai",
        cache::SAMPLING_TARGET,
        "thread-switch",
    );
    let first_shake = cache_row(
        2,
        100,
        "model=gpt-5.6-luna provider_id=openai cache_ttl_secs=3600 cache_ttl_source=builtin_openai turn_id=turn-1 trigger=automatic tokens_freed=100 [shake]",
        SHAKE_TARGET,
        "thread-switch",
    );
    let first_followup = cache_row(
        3,
        101,
        "model=gpt-5.6-luna codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=60 codex.turn.token_usage.total_tokens=90",
        "codex_otel",
        "thread-switch",
    );
    // User switches models mid-thread before the second Shake runs.
    let switched_turn_before_second_shake = cache_row(
        4,
        150,
        "model=gpt-6-astra codex.turn.token_usage.input_tokens=120 codex.turn.token_usage.cached_input_tokens=0 codex.turn.token_usage.non_cached_input_tokens=120 codex.turn.token_usage.cache_write_input_tokens=120 codex.turn.token_usage.total_tokens=150",
        "codex_otel",
        "thread-switch",
    );
    let second_sampling = cache_row(
        5,
        200,
        "model=gpt-6-astra provider_id=anthropic",
        cache::SAMPLING_TARGET,
        "thread-switch",
    );
    // Second Shake omits inline `model=` and must inherit the switched model `gpt-6-astra`.
    let second_shake = cache_row(
        6,
        600,
        "provider_id=anthropic cache_ttl_secs=300 cache_ttl_source=provider_override turn_id=turn-3 trigger=automatic_cold_resume tokens_freed=60 [shake]",
        SHAKE_TARGET,
        "thread-switch",
    );
    let second_followup = cache_row(
        7,
        601,
        "model=gpt-6-astra codex.turn.token_usage.input_tokens=70 codex.turn.token_usage.cached_input_tokens=10 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=60 codex.turn.token_usage.total_tokens=85",
        "codex_otel",
        "thread-switch",
    );

    // Intentionally pass rows out of `id` order to confirm chronological attribution.
    let report = build_report_with_sampling(
        &[
            second_followup,
            second_shake,
            switched_turn_before_second_shake,
            first_followup,
            first_shake,
            first_sampling.clone(),
            second_sampling.clone(),
        ],
        &HashMap::from([(2, Some(first_sampling)), (6, Some(second_sampling))]),
        0,
        3,
    );

    assert_eq!(report.shakes.len(), 2);
    // Shake 1 stops at the model switch to gpt-6-astra and does not claim row 4.
    assert_eq!(report.shakes[0].model, "gpt-5.6-luna");
    assert_eq!(report.shakes[0].provider_id.as_deref(), Some("openai"));
    assert_eq!(report.shakes[0].following_prompts_observed, 1);
    assert_eq!(report.shakes[0].observed_total_tokens, 90);
    assert_eq!(report.shakes[0].cache_rewrite_burn_tokens, Some(60));
    assert_eq!(report.shakes[0].incremental_cache_rewrite_tokens, 60);
    assert_eq!(report.shakes[0].likely_saved_tokens, 80);
    assert_eq!(report.shakes[0].net_estimated_tokens, 20);

    // Shake 2 inherits gpt-6-astra and only claims row 7.
    assert_eq!(report.shakes[1].model, "gpt-6-astra");
    assert_eq!(report.shakes[1].provider_id.as_deref(), Some("anthropic"));
    assert_eq!(report.shakes[1].cache_state, "likely_expired");
    assert_eq!(report.shakes[1].following_prompts_observed, 1);
    assert_eq!(report.shakes[1].observed_total_tokens, 85);
    assert_eq!(report.shakes[1].cache_rewrite_burn_tokens, Some(60));
    assert_eq!(report.shakes[1].incremental_cache_rewrite_tokens, 0);
    assert_eq!(report.shakes[1].likely_saved_tokens, 60);
    assert_eq!(report.shakes[1].net_estimated_tokens, 60);

    // No follow-up is double-counted; row 4 remains in observed turn usage for gpt-6-astra.
    assert_eq!(report.totals.following_prompts_observed, 2);
    assert_eq!(report.totals.observed_total_tokens, 325);
    assert_eq!(report.totals.quota_usage_tokens, 325);
    assert_eq!(report.totals.cache_read_tokens, 30);

    assert_eq!(report.models.len(), 2);
    assert_eq!(report.models[0].model, "gpt-5.6-luna");
    assert_eq!(report.models[0].observed_total_tokens, 90);
    assert_eq!(report.models[0].likely_saved_tokens, 80);
    assert_eq!(report.models[0].net_estimated_tokens, 20);

    assert_eq!(report.models[1].model, "gpt-6-astra");
    assert_eq!(report.models[1].observed_total_tokens, 235);
    assert_eq!(report.models[1].quota_usage_tokens, 235);
    assert_eq!(report.models[1].likely_saved_tokens, 60);
    assert_eq!(report.models[1].net_estimated_tokens, 60);

    insta::assert_snapshot!(
        render_report(&report, false),
        @"
    Shake stats since 1970-01-01T00:00:00+00:00
      shakes: 2
      tokens shaken out: 160
      cache reads: 30 tokens
      cache rewrite burn proxy: 120 tokens across 2 observed following prompts
      observed token usage: 325 total tokens
      subscription quota counter: unavailable (no independent provider-reported quota counter)
      likely saved in following prompts: 140 tokens across 2 prompts
      net estimated input impact: 80 tokens
      incremental rewrite estimate: 60 tokens
      cache states: warm=1 likely_expired=1 unknown=0

    By model
      gpt-5.6-luna         shakes=1   freed=100       reads=20        observed_tokens=90        rewrite=60        incremental=60        saved=80        net=20 states=1/0/0 provisional=0
      gpt-6-astra          shakes=1   freed=60        reads=10        observed_tokens=235       rewrite=60        incremental=0         saved=60        net=60 states=0/1/0 provisional=0

    Shakes by turn
      1970-01-01T00:01:40+00:00 automatic provider=openai gpt-5.6-luna turn=turn-1 freed=100 cache_state=warm idle_secs=100.000000000 ttl_secs=3600 ttl_source=builtin_openai evidence=historical_timestamp confidence=lower_than_runtime_clock rewrite=60 incremental=60 saved=80 net=20
        previous sampling: 1970-01-01T00:00:00+00:00 (historical timestamp; lower confidence than runtime clock)
      1970-01-01T00:10:00+00:00 automatic_cold_resume provider=anthropic gpt-6-astra turn=turn-3 freed=60 cache_state=likely_expired idle_secs=400.000000000 ttl_secs=300 ttl_source=provider_override evidence=historical_timestamp confidence=lower_than_runtime_clock rewrite=60 incremental=0 saved=60 net=60
        previous sampling: 1970-01-01T00:03:20+00:00 (historical timestamp; lower confidence than runtime clock)

      note: Cache reads and total tokens are observed token telemetry across turns in the window; no independent provider-reported subscription-quota counter is available, so legacy JSON quota_usage_tokens fields report observed total tokens rather than plan quota consumption. Rewrite burn is a raw proxy for the first uncached follow-up input, not necessarily a provider cache-write charge. Incremental rewrite is zero when the cache is likely expired and otherwise uses that proxy; net is saved-input proxy minus incremental rewrite, an estimate rather than confirmed quota savings. Historical timestamp evidence has lower confidence than runtime clock evidence. Unknown-derived estimates are provisional, and no cache state guarantees a provider cache hit.
    "
    );
}

#[test]
fn report_handles_missing_and_empty_models_without_leaking_or_double_counting() {
    let mut threadless_noise = row(1, "codex_core::other", "model=leaked-model", "ignored");
    threadless_noise.thread_id = None;
    let mut threadless_shake = row(
        2,
        SHAKE_TARGET,
        "previous_model=stale-model model=\"\" [shake] tokens_freed=40",
        "ignored",
    );
    threadless_shake.thread_id = None;

    let missing_model_shake_1 = row(
        3,
        SHAKE_TARGET,
        "[shake] tokens_freed=100",
        "thread-missing",
    );
    let missing_model_usage_1 = row(
        4,
        "codex_otel",
        "codex.turn.token_usage.input_tokens=80 codex.turn.token_usage.cached_input_tokens=20 codex.turn.token_usage.non_cached_input_tokens=60 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=90",
        "thread-missing",
    );
    let missing_model_shake_2 = row(5, SHAKE_TARGET, "[shake] tokens_freed=50", "thread-missing");
    let missing_model_usage_2 = row(
        6,
        "codex_otel",
        "codex.turn.token_usage.input_tokens=40 codex.turn.token_usage.cached_input_tokens=10 codex.turn.token_usage.non_cached_input_tokens=30 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=45",
        "thread-missing",
    );
    let sampling_seed_only_shake = cache_row(
        10,
        100,
        "provider_id=openai cache_ttl_secs=3600 cache_ttl_source=builtin_openai trigger=manual [shake] tokens_freed=30",
        SHAKE_TARGET,
        "thread-seeded",
    );
    let out_of_window_sampling = cache_row(
        9,
        0,
        "model=gpt-5.6-sol provider_id=openai codex.turn.token_usage.input_tokens=500 codex.turn.token_usage.cached_input_tokens=500 codex.turn.token_usage.non_cached_input_tokens=0 codex.turn.token_usage.cache_write_input_tokens=0 codex.turn.token_usage.total_tokens=500",
        cache::SAMPLING_TARGET,
        "thread-seeded",
    );

    let report = build_report_with_sampling(
        &[
            threadless_noise,
            threadless_shake,
            missing_model_shake_1,
            missing_model_usage_1,
            missing_model_shake_2,
            missing_model_usage_2,
            sampling_seed_only_shake,
        ],
        &HashMap::from([(10, Some(out_of_window_sampling))]),
        0,
        3,
    );

    assert_eq!(report.shakes.len(), 4);
    // Threadless Shake does not inherit unrelated threadless `model=` or `previous_model=`.
    assert_eq!(report.shakes[0].model, "unknown");
    assert_eq!(report.shakes[0].following_prompts_observed, 0);
    // Missing-model Shakes on the same thread do not double count follow-ups.
    assert_eq!(report.shakes[1].model, "unknown");
    assert_eq!(report.shakes[1].following_prompts_observed, 1);
    assert_eq!(report.shakes[2].model, "unknown");
    assert_eq!(report.shakes[2].following_prompts_observed, 1);
    // Shake without inline `model=` can resolve model from out-of-window sampling seed
    // without adding that seed row to observed usage totals.
    assert_eq!(report.shakes[3].model, "gpt-5.6-sol");
    assert_eq!(report.shakes[3].cache_state, "warm");

    assert_eq!(report.totals.following_prompts_observed, 2);
    assert_eq!(report.totals.observed_total_tokens, 135);
    assert_eq!(report.totals.quota_usage_tokens, 135);
    assert!(!report.subscription_quota.independent_counter_available);
}
